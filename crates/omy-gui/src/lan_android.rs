//! 局域网功能在 Android 上额外要做的事：搜索时拿组播锁，共享时开前台服务。
//!
//! 为什么需要见 `LanPlugin.kt` 与 `ShareService.kt`。其他平台上都是空操作。

use tauri::AppHandle;

#[cfg(target_os = "android")]
mod imp {
    use tauri::plugin::PluginHandle;

    pub struct LanPlugin(PluginHandle<tauri::Wry>);

    /// 注册插件。在 `tauri::Builder::plugin` 里调用。
    pub fn init() -> tauri::plugin::TauriPlugin<tauri::Wry> {
        tauri::plugin::Builder::new("omy-lan")
            .setup(|app, api| {
                let handle = api.register_android_plugin("org.omy.app", "LanPlugin")?;
                tauri::Manager::manage(app, LanPlugin(handle));
                Ok(())
            })
            .build()
    }

    /// 调一个没有返回值的插件命令，成功返回 `true`。
    pub fn run(app: &tauri::AppHandle, command: &str) -> bool {
        use tauri::Manager as _;
        let Some(plugin) = app.try_state::<LanPlugin>() else {
            return false;
        };
        match plugin.0.run_mobile_plugin::<serde::de::IgnoredAny>(command, ()) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("[omy] {command} 失败: {e}");
                false
            }
        }
    }
}

#[cfg(target_os = "android")]
pub use imp::init;

/// 搜索期间持有的组播锁，丢弃时放掉。
pub struct SearchGuard {
    #[cfg(target_os = "android")]
    app: AppHandle,
}

/// 开始搜索。会阻塞，在阻塞线程里调用。
#[must_use]
pub fn search(app: &AppHandle) -> SearchGuard {
    #[cfg(target_os = "android")]
    {
        // 拿不到锁也照样搜：有的手机不拿锁也收得到，况且地址还可以手动输
        imp::run(app, "beginSearch");
        SearchGuard { app: app.clone() }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        SearchGuard {}
    }
}

#[cfg(target_os = "android")]
impl Drop for SearchGuard {
    fn drop(&mut self) {
        imp::run(&self.app, "endSearch");
    }
}

/// 共享开始了。返回切到后台以后还能不能继续共享。
pub async fn sharing_started(app: &AppHandle) -> bool {
    #[cfg(target_os = "android")]
    {
        // 第一次会弹通知权限，等用户点完才返回，不能占着异步线程
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || imp::run(&app, "beginSharing"))
            .await
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        true
    }
}

/// 共享停止了。
pub async fn sharing_stopped(app: &AppHandle) {
    #[cfg(target_os = "android")]
    {
        let app = app.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || imp::run(&app, "endSharing")).await;
    }
    #[cfg(not(target_os = "android"))]
    let _ = app;
}
