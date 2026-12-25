package org.omy.app

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.wifi.WifiManager
import android.os.Build
import app.tauri.PermissionState
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.Plugin

/** 放在顶层的理由同 StoragePlugin 的 ALIAS_LEGACY_STORAGE。 */
private const val ALIAS_NOTIFICATIONS = "notifications"

/**
 * 局域网功能在 Android 上额外需要的两样东西。
 *
 * - **组播锁**：系统为了省电默认把组播包丢在网卡上。不拿锁的话，mDNS 搜索收不到
 *   任何应答，共享时别的设备也搜不到这台手机，而两边都没有报错。
 * - **前台服务**：切到后台几分钟后系统会停掉进程的网络，正在传的文件就断了。
 */
@TauriPlugin(
  permissions = [
    Permission(strings = [Manifest.permission.POST_NOTIFICATIONS], alias = ALIAS_NOTIFICATIONS),
  ]
)
class LanPlugin(private val activity: Activity) : Plugin(activity) {
  /** 搜索用的锁。计数的：连点两次搜索时，先结束的那次不能把后一次的锁也放掉。 */
  private val searchLock: WifiManager.MulticastLock? by lazy { multicastLock(activity, "omy:search") }

  @Command
  fun beginSearch(invoke: Invoke) {
    searchLock?.acquire()
    invoke.resolve()
  }

  @Command
  fun endSearch(invoke: Invoke) {
    searchLock?.let { if (it.isHeld) it.release() }
    invoke.resolve()
  }

  /**
   * 开始共享：启动前台服务，并在 Android 13+ 上申请通知权限。
   *
   * 不给通知权限也照常共享，只是通知栏里看不到，所以先启动服务再问。
   */
  @Command
  fun beginSharing(invoke: Invoke) {
    if (!startService(invoke)) return
    if (
      Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
      getPermissionState(ALIAS_NOTIFICATIONS) != PermissionState.GRANTED
    ) {
      requestPermissionForAlias(ALIAS_NOTIFICATIONS, invoke, "onNotificationsResult")
      return
    }
    invoke.resolve()
  }

  @PermissionCallback
  fun onNotificationsResult(invoke: Invoke) {
    // 授权之前发出的通知不会自己冒出来，要重发一次。问的时候用户可能已经停止了共享，
    // 那时不能再把服务拉起来
    if (ShareService.running && !startService(invoke)) return
    invoke.resolve()
  }

  @Command
  fun endSharing(invoke: Invoke) {
    activity.stopService(Intent(activity, ShareService::class.java))
    invoke.resolve()
  }

  /** 启动失败时已经 reject，返回 false。 */
  private fun startService(invoke: Invoke): Boolean =
    try {
      // 用 startService 而不是 startForegroundService：共享都是用户在界面上点的，应用
      // 在前台。后者承诺必须转成前台服务，转不成时系统会直接让应用崩溃
      activity.startService(Intent(activity, ShareService::class.java))
      true
    } catch (e: IllegalStateException) {
      invoke.reject("应用不在前台，不能启动后台共享", "not_in_foreground")
      false
    }
}

/** 建一个组播锁。没有 Wi-Fi 的设备上返回 null。 */
internal fun multicastLock(context: Context, tag: String): WifiManager.MulticastLock? =
  // 必须用 applicationContext：Android 7 以前拿 Activity 取 WifiManager 会泄漏它
  (context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager)
    ?.createMulticastLock(tag)
