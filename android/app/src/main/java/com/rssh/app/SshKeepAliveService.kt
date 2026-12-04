package com.rssh.app

import android.app.Activity
import android.app.ForegroundServiceStartNotAllowedException
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.Plugin
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

@InvokeArg
class SshKeepAliveArgs {
    var active: Boolean = false
}

@TauriPlugin
class SshKeepAlivePlugin(activity: Activity) : Plugin(activity) {
    private val context = activity.applicationContext

    @Command
    fun setActive(invoke: Invoke) {
        SshKeepAliveService.setActive(context, invoke.parseArgs(SshKeepAliveArgs::class.java).active)
        invoke.resolve()
    }
}

class SshKeepAliveService : Service() {
    companion object {
        private const val CHANNEL = "ssh_sessions"
        private const val NOTIFICATION_ID = 1
        private val active = MutableStateFlow(false)
        internal val sessionsActive = active.asStateFlow()

        // Plugin commands, Activity callbacks, and Service callbacks run on the main thread.
        private var starting = false
        private var foreground: SshKeepAliveService? = null

        internal fun setActive(context: Context, enabled: Boolean) {
            active.value = enabled
            if (enabled) startIfNeeded(context) else foreground?.stop()
        }

        internal fun startIfNeeded(context: Context) {
            if (!active.value || starting || foreground != null) return
            try {
                ContextCompat.startForegroundService(context, Intent(context, SshKeepAliveService::class.java))
                starting = true
            } catch (error: IllegalStateException) {
                if (!isBackgroundStartDenied(error)) throw error
                Log.w("RsshSsh", "SSH service start deferred until RSSH returns to the foreground", error)
            }
        }

        private fun isBackgroundStartDenied(error: IllegalStateException): Boolean =
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && error is ForegroundServiceStartNotAllowedException
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        starting = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            getSystemService(NotificationManager::class.java).createNotificationChannel(
                NotificationChannel(CHANNEL, getString(R.string.ssh_sessions_channel), NotificationManager.IMPORTANCE_LOW)
            )
        }
        val openApp = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val notification = NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_ssh_notification)
            .setContentTitle(getString(R.string.main_activity_title))
            .setContentText(getString(R.string.ssh_sessions_notification))
            .setContentIntent(openApp)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
        try {
            startForeground(NOTIFICATION_ID, notification)
        } catch (error: IllegalStateException) {
            if (!isBackgroundStartDenied(error)) throw error
            Log.w("RsshSsh", "Android refused to promote the SSH service", error)
            stopSelf()
            return START_NOT_STICKY
        }
        foreground = this
        // The last connection can close while Android is delivering the start.
        // Fulfil startForegroundService's promotion deadline before stopping.
        if (!active.value) stop()
        return START_NOT_STICKY
    }

    private fun stop() {
        foreground = null
        stopSelf()
    }

    override fun onDestroy() {
        if (foreground === this) foreground = null
        super.onDestroy()
    }
}
