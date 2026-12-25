//! 换数据中心。
//!
//! 账号固定住在某一个数据中心，文件也各有存放处。请求发错了地方，服务端不会
//! 代转，而是回 303 说清楚该去哪个。grammers 的 `invoke` **不会**自己跟过去，
//! 只有它的高层封装会，而那些封装在若干分支上 panic，我们没用。

use grammers_client::InvocationError;
use grammers_mtsender::SenderPoolHandle;
use grammers_session::Session as _;
use grammers_session::storages::MemorySession;

/// 服务端要求换到的数据中心；不是这类错误时返回 `None`。
///
/// 覆盖 `PHONE_MIGRATE` / `USER_MIGRATE` / `NETWORK_MIGRATE` / `FILE_MIGRATE`：
/// 它们的共同点是代码 303，编号在错误名尾部。
pub(super) fn migrate_target(e: &InvocationError) -> Option<i32> {
    let InvocationError::Rpc(r) = e else { return None };
    if r.code != 303 {
        return None;
    }
    // 没带编号就当普通错误报出去。填 0 的话之后每个请求都会发往不存在的 DC 0
    r.value.and_then(|v| i32::try_from(v).ok()).filter(|dc| *dc > 0)
}

/// 登录过程中把主数据中心切到 `dc`，并断开旧的那条连接。
///
/// 断开用 `disconnect_from_dc`，**不能用 `Client::disconnect`**：后者名字像是
/// 断开连接，实际会让整个后台任务退出，之后的请求一个都发不出去。
pub(super) async fn move_home(
    session: &MemorySession,
    pool: &SenderPoolHandle,
    dc: i32,
) -> Result<(), String> {
    let old = session.home_dc_id().map_err(|e| e.to_string())?;
    session.set_home_dc_id(dc).await.map_err(|e| e.to_string())?;
    if old != dc {
        pool.disconnect_from_dc(old);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::tl;
    use grammers_mtsender::SenderPool;
    use std::sync::Arc;

    fn rpc(code: i32, message: &str) -> InvocationError {
        InvocationError::Rpc(
            tl::types::RpcError { error_code: code, error_message: message.to_owned() }.into(),
        )
    }

    /// 只认 303，并且要真的带编号。
    ///
    /// 不这样会怎样：编号缺失时被当成 DC 0，主数据中心就此设坏，后面全部失败。
    #[test]
    fn only_a_303_with_a_number_names_a_target() {
        assert_eq!(migrate_target(&rpc(303, "PHONE_MIGRATE_5")), Some(5));
        assert_eq!(migrate_target(&rpc(303, "FILE_MIGRATE_1")), Some(1));
        assert_eq!(migrate_target(&rpc(303, "PHONE_MIGRATE")), None);
        assert_eq!(migrate_target(&rpc(420, "FLOOD_WAIT_5")), None);
        assert_eq!(migrate_target(&InvocationError::Dropped), None);
    }

    /// 换完之后连接池必须还活着。
    ///
    /// 不这样会怎样：扫码登录遇到换数据中心时，后台任务被一起停掉，接下来重新
    /// 取二维码必定失败，这个账号怎么都登录不了。
    #[tokio::test]
    async fn moving_home_keeps_the_pool_running() {
        let session = Arc::new(MemorySession::default());
        let SenderPool { runner, handle, .. } = SenderPool::new(Arc::clone(&session), 1);
        let task = tokio::spawn(async move {
            runner.run().await;
        });
        let old = session.home_dc_id().expect("默认数据中心");
        let new = if old == 4 { 5 } else { 4 };
        move_home(&session, &handle.thin, new).await.expect("切换");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(session.home_dc_id().expect("新数据中心"), new);
        assert!(!task.is_finished(), "后台任务不能跟着退出");
        task.abort();
    }
}
