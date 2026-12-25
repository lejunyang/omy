//! 同一个位置同一时刻只建一条连接。
//!
//! 进入一个 Telegram 位置会同时发出好几个命令（列目录、取能力、取缩略图……），
//! 每个都会先确认连接。各自判断、各自去连的话，会用同一份登录态并排建出好几条
//! 主连接——Telegram 要求主数据中心只有一条，违反时登录态可能被作废。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::commands::{CmdError, CmdResult};

/// 上一次建连失败的时刻与原因；成功过则为空。
type Turn = tokio::sync::Mutex<Option<(Instant, CmdError)>>;

/// 按位置排队的建连闸门。
#[derive(Default)]
pub struct ConnectGate(Mutex<HashMap<String, Arc<Turn>>>);

impl ConnectGate {
    /// `ready` 为假时执行 `connect`；别人正在连同一个位置就等他的结果。
    ///
    /// # Errors
    ///
    /// 建连失败时返回，排队等着的人拿到同一个错误。
    pub async fn once<R, C, F>(&self, id: &str, ready: R, connect: C) -> CmdResult<()>
    where
        R: Fn() -> bool,
        C: FnOnce() -> F,
        F: Future<Output = CmdResult<()>>,
    {
        if ready() {
            return Ok(());
        }
        let asked = Instant::now();
        let turn = match self.0.lock() {
            Ok(mut m) => Arc::clone(m.entry(id.to_owned()).or_default()),
            Err(_) => return Err(CmdError::code("remote_failed")),
        };
        let mut last = turn.lock().await;
        if ready() {
            return Ok(());
        }
        // 排队期间前面那次刚失败：再连一遍多半还是失败，而连不上要等几十秒，
        // 十个命令挨个重试的话界面会转上好几分钟
        if let Some((at, e)) = &*last
            && *at >= asked
        {
            return Err(e.clone());
        }
        let result = connect().await;
        *last = result.as_ref().err().map(|e| (Instant::now(), e.clone()));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    async fn five_at_once(gate: &ConnectGate, up: &AtomicBool, tries: &AtomicUsize, ok: bool) -> usize {
        let one = || {
            gate.once(
                "p1",
                || up.load(Ordering::SeqCst),
                || async {
                    tries.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    up.store(ok, Ordering::SeqCst);
                    if ok { Ok(()) } else { Err(CmdError::code("tg_network")) }
                },
            )
        };
        let (a, b, c, d, e) = tokio::join!(one(), one(), one(), one(), one());
        [a, b, c, d, e].iter().filter(|r| r.is_ok()).count()
    }

    /// 五个命令同时进来只连一次，成败都一样；失败之后再来的要重新试。
    ///
    /// 不这样会怎样：并排的几条主连接可能让服务端作废登录态，用户得重新登录；
    /// 失败被一直记着的话，网络恢复后也连不上了。
    #[tokio::test]
    async fn concurrent_callers_share_one_attempt() {
        let (gate, up, tries) = (ConnectGate::default(), AtomicBool::new(false), AtomicUsize::new(0));
        assert_eq!(five_at_once(&gate, &up, &tries, false).await, 0);
        assert_eq!(tries.load(Ordering::SeqCst), 1, "失败的结果也要共用");
        assert_eq!(five_at_once(&gate, &up, &tries, true).await, 5);
        assert_eq!(tries.load(Ordering::SeqCst), 2);
        assert_eq!(five_at_once(&gate, &up, &tries, true).await, 5);
        assert_eq!(tries.load(Ordering::SeqCst), 2, "已经连上就不该再连");
    }
}
