package org.omy.app

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat

/**
 * 共享期间的前台服务。
 *
 * 它自己不传文件：共享服务跑在同一进程的 Rust 侧，这里只负责让系统别停掉进程、
 * 别切断网络，并让用户随时看得见「正在共享」。
 *
 * 类型是 connectedDevice（与局域网里的其他设备通信），不是 dataSync：后者从
 * Android 15 起一天最多跑 6 小时，到点就被系统停掉。
 */
class ShareService : Service() {
  private var multicast: WifiManager.MulticastLock? = null
  private var wake: PowerManager.WakeLock? = null

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    try {
      val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
      } else {
        0
      }
      ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(), type)
    } catch (e: RuntimeException) {
      // 系统不让转成前台服务时，共享在应用开着的时候仍然能用，不该让应用崩掉
      Log.w("omy", "无法转为前台服务", e)
      stopSelf()
      return START_NOT_STICKY
    }
    running = true
    if (multicast == null) {
      multicast = multicastLock(this, "omy:share")?.apply { acquire() }
    }
    if (wake == null) {
      // 熄屏后 CPU 会睡，对方的请求要等下一次唤醒才有人理
      wake = getSystemService(PowerManager::class.java)
        ?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "omy:share")
        ?.apply { acquire() }
    }
    // 不要 STICKY：进程被杀时共享也没了，系统只把服务拉起来会显示一个假的「正在共享」
    return START_NOT_STICKY
  }

  override fun onDestroy() {
    running = false
    multicast?.let { if (it.isHeld) it.release() }
    wake?.let { if (it.isHeld) it.release() }
    super.onDestroy()
  }

  private fun notification() =
    NotificationCompat.Builder(this, channel())
      .setSmallIcon(R.drawable.ic_share_notification)
      .setContentTitle(getString(R.string.share_notification_title))
      .setContentText(getString(R.string.share_notification_text))
      .setOngoing(true)
      .setContentIntent(
        packageManager.getLaunchIntentForPackage(packageName)?.let {
          PendingIntent.getActivity(this, 0, it, PendingIntent.FLAG_IMMUTABLE)
        },
      )
      .build()

  private fun channel(): String {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      // LOW：常驻通知，不该响铃
      val channel = NotificationChannel(
        CHANNEL_ID,
        getString(R.string.share_notification_channel),
        NotificationManager.IMPORTANCE_LOW,
      )
      getSystemService(NotificationManager::class.java)?.createNotificationChannel(channel)
    }
    return CHANNEL_ID
  }

  companion object {
    private const val CHANNEL_ID = "share"
    private const val NOTIFICATION_ID = 1

    /** 服务是否在跑。只在主线程读写。 */
    @Volatile
    var running = false
      private set
  }
}
