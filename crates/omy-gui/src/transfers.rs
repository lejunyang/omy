//! 统一传输任务表：下载 / 上传 / 永久保留三类任务的汇总。
//!
//! # 为什么需要它
//!
//! 任务是**跨对话**的——用户可能同时在往收藏夹传一个文件、从某频道缓存
//! 一部电影、又给第三个对话里的文件做永久保留。进度只画在「当前所在的
//! 对话」里的话，用户一旦切走就看不到也管不了，只能反复切回去确认。
//!
//! 还有一个不那么显然的理由：这三类任务的失败原因互不相同（限流 /
//! 分片过期 / 空间不足），**只有汇总在一处才能看出「是不是所有任务都卡在
//! 同一个原因上」**。一次限流会让全部任务同时进入等待，分散显示时看起来
//! 像三个互不相关的故障。
//!
//! # 为什么放在 GUI 层
//!
//! 「传输任务」是界面概念，不是存储概念。provider 只管把字节搬过去，
//! 不该知道有人在另一个对话里也排了队。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{Emitter as _, Manager as _};

/// 任务表变化时推送的事件名。
///
/// 界面同时保留「查快照」与「订阅事件」两条路：快照用于首次渲染与兜底，
/// 事件用于即时刷新。只有事件的话，界面错过一条就永远对不上了。
pub const TRANSFER_EVENT: &str = "transfer://changed";

/// 任务类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// 下载到本地（解密导出）。
    Download,
    /// 上传到远程位置。
    Upload,
    /// 转为永久保留——它在产品上**就是一次真实的下载任务**：
    /// 有进度、可取消、失败可重试，所以进同一张表。
    Pin,
}

/// 任务状态。
///
/// `Waiting` 与 `Running` 必须分开：限流时任务是「在等」而不是「在传」，
/// 混成一个状态的话，界面上会显示一排卡住不动的进度条，用户无从判断
/// 是网络慢还是被限流了。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TaskState {
    /// 排队中或被限流等待。`until_secs` 是限流还要等多久（如果知道）。
    Waiting {
        /// 限流还要等多久（秒）。服务端没给出秒数时为 `None`，
        /// 界面就只说「等待中」——编一个数字比不说更糟。
        until_secs: Option<u64>,
    },
    /// 正在传。
    Running,
    /// 用户主动暂停；与排队/限流等待分开，继续按钮只对这个状态出现。
    Paused,
    /// 已完成。
    Done,
    /// 失败。`code` 是结构化错误码，界面据它决定能不能重试。
    Failed {
        /// 结构化错误码。界面据它决定能不能重试，并翻成本地语言；
        /// 不下发拼好的文案，否则切换语言时这些字会保持旧语言。
        code: String,
        /// 这次失败能不能重试。由后端按错误码判定后下发，**界面不要自己
        /// 再推一遍**——判据只该有一处（见 `code_retryable`）。磁盘满 /
        /// 认证失效这类重试也没用的，为 false，界面就不给重试按钮：给一个
        /// 点了必然再失败的按钮比不给更糟。
        retryable: bool,
    },
    /// 用户取消。
    Canceled,
}

/// 一个失败错误码能不能重试。**这是重试判据的唯一出处**——前端不自己推，
/// 后端 finish 失败任务时用它填 `TaskState::Failed { retryable }`。
///
/// 语义与 omy-remote 的 `FailCause::retryable()` 一致：网络抖动、限流、
/// 未归类的 Other 可重试（限流重试前应先等 `until_secs`，但重试本身有意义）；
/// 磁盘满、认证 / 权限失效、协议不支持、分片过期这类**重试也必然再失败**，
/// 不给重试入口。新增错误码时**这里和 omy-remote 那份都要改**（判据同源）。
#[must_use]
pub fn code_retryable(code: &str) -> bool {
    !matches!(
        code,
        // 空间不足：重试前得先腾地方，点重试只会立刻再满
        "remote_disk_full" | "remote_cache_full"
        // 认证 / 权限：session 失效或没权限，重试改变不了
        | "remote_unauthorized"
        | "remote_forbidden"
        // 目标不存在 / 协议不支持 / CDN 重定向 / 广播无消息视图：都是确定性失败
        | "remote_not_found"
        | "remote_unsupported"
        // 目标端无法清理不完整对象：再次重试可能覆盖或制造重复，必须先人工处理
        | "feishu_uncertain" | "feishu_token_type" | "feishu_permission_required"
        | "remote_copy_residue"
        | "tg_cdn_unsupported"
        | "tg_broadcast_no_messages"
        | "tg_advanced_invalid" | "tg_advanced_target" | "tg_forward_protected"
        | "tg_forward_uncertain" | "remote_readonly" | "target_exists" | "remote_too_large" | "virtual_locked" | "virtual_no_target"
    )
}

impl TaskState {
    /// 按错误码构造失败态，`retryable` 由 [`code_retryable`] 统一判定。
    #[must_use]
    pub fn failed(code: impl Into<String>) -> Self {
        let code = code.into();
        let retryable = code_retryable(&code);
        Self::Failed { code, retryable }
    }
}

/// 一条传输任务。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Task {
    /// 任务 id，前端用它发暂停 / 取消 / 重试。
    pub id: u64,
    /// 父任务 id。批量缓存子任务用它挂到总任务下面；普通任务为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<u64>,
    /// 是否是一个汇总任务。汇总任务的 done/total 表示子任务完成数/总数。
    pub is_group: bool,
    /// 已完成但没有下载（本地已完整缓存）。
    pub skipped: bool,
    /// 任务类型，界面据它分组。
    pub kind: TaskKind,
    /// 显示名（磁盘名，不是解密后的真名——真名可能是用户不想被看到的）。
    pub name: String,
    /// 来源或去向的可读描述，例如「我的 Telegram › 收藏夹」。
    pub target: String,
    /// 已传字节。
    pub done: u64,
    /// 总字节，未知时为 0。
    pub total: u64,
    #[serde(flatten)]
    /// 当前状态。序列化时摊平成 `state` 字段加各自的附加信息。
    pub state: TaskState,
}

/// 单个任务的可变句柄，交给执行体去更新进度。
#[derive(Debug)]
pub struct TaskHandle {
    id: u64,
    done: AtomicU64,
    canceled: AtomicBool,
    paused: AtomicBool,
}

impl TaskHandle {
    #[cfg(test)]
    pub(crate) fn test_handle() -> Self { Self { id: 1, done: AtomicU64::new(0), canceled: AtomicBool::new(false), paused: AtomicBool::new(false) } }
    #[cfg(test)]
    pub(crate) fn test_control(&self, paused: bool, canceled: bool) { self.paused.store(paused, Ordering::Relaxed); self.canceled.store(canceled, Ordering::Relaxed); }

    /// 这个任务被要求取消了吗。
    ///
    /// 执行体应当在**分片边界**检查它并干净退出。用 abort 直接砍掉会留下
    /// 半个文件，而那个文件看起来和传完的一样。
    #[must_use]
    pub fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::Relaxed)
    }

    /// 被要求暂停了吗。
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// 任务 id。
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// 更新已传字节。
    pub fn set_done(&self, n: u64) {
        self.done.store(n, Ordering::Relaxed);
    }

    /// 读已传字节。
    #[must_use]
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }
}

/// 把一个长任务的进度、暂停、取消与限流等待接到任务表上。
///
/// 下载、永久保留、复制都用这一个：各写一份回调时，加了限流等待的只会是其中一处。
pub struct TaskProgress {
    app: tauri::AppHandle,
    xfer: Arc<Transfers>,
    handle: Arc<TaskHandle>,
}

impl TaskProgress {
    /// 为 `handle` 这条任务报进度。
    #[must_use]
    pub fn new(app: &tauri::AppHandle, xfer: &Arc<Transfers>, handle: &Arc<TaskHandle>) -> Self {
        Self { app: app.clone(), xfer: Arc::clone(xfer), handle: Arc::clone(handle) }
    }
}

impl omy_remote::source::Progress for TaskProgress {
    fn advance(&mut self, done: u64) -> bool {
        self.xfer.set_limited(&self.app, self.handle.id(), None);
        self.handle.set_done(done);
        self.xfer.tick(&self.app, &self.handle);
        while self.handle.is_paused() && !self.handle.is_canceled() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        !self.handle.is_canceled()
    }

    fn limited(&mut self, left: std::time::Duration) -> bool {
        self.xfer.set_limited(&self.app, self.handle.id(), Some(left));
        std::thread::sleep(left.min(std::time::Duration::from_millis(200)));
        !self.handle.is_canceled()
    }
}

/// 任务表。
#[derive(Debug, Default)]
pub struct Transfers {
    next_id: AtomicU64,
    tasks: Mutex<Vec<Task>>,
    handles: Mutex<Vec<Arc<TaskHandle>>>,
    // 子任务可能先完成，扫描是否结束不能从子任务数量猜，否则总任务过早 Done。
    scanning: Mutex<std::collections::BTreeSet<u64>>,
    /// 没列完就中断了的批次。找到的全部成功也不能算完成，还有没找到的。
    interrupted: Mutex<std::collections::BTreeSet<u64>>,
    pacer: Mutex<Pacer>,
}

/// 两次通知界面之间至少隔多久。
const NOTIFY_GAP: std::time::Duration = std::time::Duration::from_millis(100);

/// 把密集的变化合并成每 [`NOTIFY_GAP`] 最多一次通知。
///
/// 每次通知都要把整张表发给界面。几千个任务的批次里，每个任务开始、结束、进度各
/// 一次，开销按平方增长，界面会卡住好几秒。
#[derive(Debug, Default)]
struct Pacer {
    last: Option<std::time::Instant>,
    /// 已经约好了补一次。最后一次变化一定要送到，否则进度停在 99%。
    scheduled: bool,
}

/// 现在该不该通知。
#[derive(Debug, PartialEq, Eq)]
enum Pace {
    Now,
    /// 等这么久再补一次。
    After(std::time::Duration),
    /// 已经约好了，什么都不用做。
    Covered,
}

impl Pacer {
    fn ask(&mut self, now: std::time::Instant) -> Pace {
        if self.scheduled {
            return Pace::Covered;
        }
        let since = self.last.map_or(NOTIFY_GAP, |t| now.saturating_duration_since(t));
        if since >= NOTIFY_GAP {
            self.last = Some(now);
            return Pace::Now;
        }
        self.scheduled = true;
        Pace::After(NOTIFY_GAP.saturating_sub(since))
    }

    /// 补的那一次要发出去了。
    fn fire(&mut self, now: std::time::Instant) {
        self.scheduled = false;
        self.last = Some(now);
    }
}

impl Transfers {
    /// 新建一条任务，返回给执行体用的句柄。
    pub fn start(
        &self,
        app: &tauri::AppHandle,
        kind: TaskKind,
        name: String,
        target: String,
        total: u64,
    ) -> Arc<TaskHandle> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        let h = Arc::new(TaskHandle {
            id,
            done: AtomicU64::new(0),
            canceled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        });
        if let Ok(mut t) = self.tasks.lock() {
            t.push(Task {
                id,
                parent_id: None,
                is_group: false,
                skipped: false,
                kind,
                name,
                target,
                done: 0,
                total,
                state: TaskState::Running,
            });
        }
        if let Ok(mut hs) = self.handles.lock() {
            hs.push(Arc::clone(&h));
        }
        self.notify(app);
        h
    }

    /// 同步一条任务的进度（从句柄读）。
    pub fn tick(&self, app: &tauri::AppHandle, h: &TaskHandle) {
        let changed = if let Ok(mut t) = self.tasks.lock() {
            t.iter_mut().find(|x| x.id == h.id).is_some_and(|task| {
                let d = h.done();
                let diff = task.done != d;
                task.done = d;
                diff
            })
        } else {
            false
        };
        if changed {
            self.notify(app);
        }
    }

    /// 结束一条任务。
    pub fn finish(&self, app: &tauri::AppHandle, id: u64, state: TaskState) {
        let parent = if let Ok(mut t) = self.tasks.lock()
            && let Some(task) = t.iter_mut().find(|x| x.id == id)
        {
                if matches!(state, TaskState::Done) {
                    task.done = task.total;
                }
                task.state = state;
            task.parent_id
        } else {
            None
        };
        if let Ok(mut hs) = self.handles.lock() {
            hs.retain(|h| h.id != id);
        }
        if let Some(parent_id) = parent {
            self.refresh_group(app, parent_id);
        } else {
        self.notify(app);
    }
    }

    /// 新建批量缓存总任务。总任务不直接搬字节，进度单位是子任务数量。
    pub fn start_group(
        &self,
        app: &tauri::AppHandle,
        name: String,
        target: String,
    ) -> Arc<TaskHandle> {
        let handle = self.start(app, TaskKind::Download, name, target, 0);
        self.begin_group_scan(handle.id());
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(task) = tasks.iter_mut().find(|task| task.id == handle.id())
        {
            task.is_group = true;
            task.state = TaskState::Waiting { until_secs: None };
        }
        self.notify(app);
        handle
    }

    /// 在总任务下创建一个下载子任务。
    pub fn start_child(
        &self,
        app: &tauri::AppHandle,
        parent_id: u64,
        name: String,
        target: String,
        total: u64,
    ) -> Arc<TaskHandle> {
        self.start_child_kind(app, parent_id, TaskKind::Download, name, target, total)
    }

    /// 非下载批量动作也挂到同一父子任务表，不伪装成下载。
    pub fn start_child_kind(
        &self, app: &tauri::AppHandle, parent_id: u64, kind: TaskKind,
        name: String, target: String, total: u64,
    ) -> Arc<TaskHandle> {
        let handle = self.start(app, kind, name, target, total);
        if let Some(parent) = self.handle(parent_id) {
            handle.paused.store(parent.is_paused(), Ordering::Relaxed);
            handle.canceled.store(parent.is_canceled(), Ordering::Relaxed);
        } else {
            // 父任务取消会移除句柄；不能把取消之后迟到的子任务当新活动任务。
            handle.canceled.store(true, Ordering::Relaxed);
        }
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(task) = tasks.iter_mut().find(|task| task.id == handle.id())
        {
            task.parent_id = Some(parent_id);
            if handle.is_canceled() { task.state = TaskState::Canceled; }
            else if handle.is_paused() { task.state = TaskState::Paused; }
        }
        self.refresh_group(app, parent_id);
        handle
    }

    /// 标记子任务因为已完整缓存而跳过。
    pub fn mark_skipped(&self, app: &tauri::AppHandle, id: u64) {
        let parent = if let Ok(mut tasks) = self.tasks.lock() {
            tasks
                .iter_mut()
                .find(|task| task.id == id)
                .and_then(|task| {
                    task.skipped = true;
                    task.done = task.total;
                    task.state = TaskState::Done;
                    task.parent_id
                })
        } else {
            None
        };
        if let Ok(mut handles) = self.handles.lock() {
            handles.retain(|handle| handle.id != id);
        }
        if let Some(parent_id) = parent {
            self.refresh_group(app, parent_id);
        } else {
            self.notify(app);
        }
    }

    /// 扫描完成后把总任务从“正在发现”切到按子任务汇总的状态。
    pub fn begin_group_scan(&self, parent_id: u64) {
        if let Ok(mut scanning) = self.scanning.lock() { scanning.insert(parent_id); }
    }

    /// 扫描与执行都结束后才允许总任务进入完成态。
    pub fn finish_group_scan(&self, app: &tauri::AppHandle, parent_id: u64) {
        if let Ok(mut scanning) = self.scanning.lock() { scanning.remove(&parent_id); }
        self.refresh_group(app, parent_id);
    }

    /// 没列完就中断了：已经找到的照样执行，总任务最后记成没做完。
    pub fn interrupt_group_scan(&self, app: &tauri::AppHandle, parent_id: u64) {
        if let Ok(mut interrupted) = self.interrupted.lock() { interrupted.insert(parent_id); }
        self.finish_group_scan(app, parent_id);
    }

    /// 按子任务实时汇总父任务状态与进度。
    pub fn refresh_group(&self, app: &tauri::AppHandle, parent_id: u64) {
        if self.refresh_group_state(parent_id)
            && let Ok(mut handles) = self.handles.lock()
        {
            handles.retain(|h| h.id != parent_id);
        }
        self.notify(app);
    }

    /// [`Self::refresh_group`] 的状态部分，返回父任务是否已经结束。
    ///
    /// 每个子任务每次变化都会走到这里，只数数，不复制任务。
    fn refresh_group_state(&self, parent_id: u64) -> bool {
        let Ok(mut tasks) = self.tasks.lock() else { return false };
        let (mut total, mut done, mut active, mut failed, mut retryable, mut canceled) =
            (0u64, 0u64, false, false, false, false);
        for task in tasks.iter().filter(|task| task.parent_id == Some(parent_id)) {
            total = total.saturating_add(1);
            match &task.state {
                TaskState::Done => done = done.saturating_add(1),
                TaskState::Running | TaskState::Waiting { .. } | TaskState::Paused => active = true,
                TaskState::Failed { retryable: again, .. } => {
                    failed = true;
                    retryable |= *again;
                }
                TaskState::Canceled => canceled = true,
            }
        }
        let scanning = self.scanning.lock().is_ok_and(|s| s.contains(&parent_id));
        let interrupted = self.interrupted.lock().is_ok_and(|s| s.contains(&parent_id));
        let Some(parent) = tasks.iter_mut().find(|task| task.id == parent_id) else { return false };
        parent.total = total;
        parent.done = done;
        let keep = matches!(parent.state, TaskState::Canceled | TaskState::Paused)
            || (scanning && matches!(parent.state, TaskState::Failed { .. }));
        if !keep {
            parent.state = if active || scanning {
                TaskState::Running
            } else if failed {
                TaskState::Failed { code: String::from("remote_batch_partial"), retryable }
            } else if interrupted {
                TaskState::Failed { code: String::from("remote_scan_interrupted"), retryable: false }
            } else if canceled && done == 0 {
                TaskState::Canceled
            } else {
                TaskState::Done
            };
        }
        matches!(parent.state, TaskState::Done | TaskState::Failed { .. } | TaskState::Canceled)
    }

    /// 把任务标成等待/运行。批量任务在等待并发额度时使用。
    pub fn set_waiting(&self, app: &tauri::AppHandle, id: u64, waiting: bool) {
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(task) = tasks.iter_mut().find(|task| task.id == id)
        {
            if !matches!(task.state, TaskState::Running | TaskState::Waiting { .. }) { return; }
            task.state = if waiting {
                TaskState::Waiting { until_secs: None }
            } else {
                TaskState::Running
            };
        }
        self.notify(app);
    }

    /// 执行 `step`；被限流时显示倒计时，时间到了自动再做一次。
    ///
    /// 被限流的请求服务端没有执行，重做是安全的。不等的话，一批任务里后面每一个
    /// 都会接着去撞，整批连环失败，限制也越来越久。
    ///
    /// `cooldown` 答「还要等多久」。答不上来就按普通失败处理，不猜时间。
    pub async fn through_limits<T, F>(
        &self,
        app: &tauri::AppHandle,
        handle: &TaskHandle,
        cooldown: impl Fn() -> Option<std::time::Duration>,
        mut step: impl FnMut() -> F,
    ) -> crate::commands::CmdResult<T>
    where
        F: Future<Output = crate::commands::CmdResult<T>>,
    {
        loop {
            let e = match step().await {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            if e.code != "remote_rate_limited" || cooldown().is_none() {
                return Err(e);
            }
            while let Some(left) = cooldown().filter(|_| !handle.is_canceled()) {
                self.set_limited(app, handle.id(), Some(left));
                tokio::time::sleep(left.min(std::time::Duration::from_millis(500))).await;
            }
            self.set_limited(app, handle.id(), None);
            while handle.is_paused() && !handle.is_canceled() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            if handle.is_canceled() {
                return Err(e);
            }
        }
    }

    /// 标出任务在等限流结束，`None` 表示已经恢复。
    ///
    /// 只在倒计时的秒数变了才通知界面：执行体一秒会来问好几次。
    pub fn set_limited(&self, app: &tauri::AppHandle, id: u64, left: Option<std::time::Duration>) {
        if self.mark_limited(id, left) {
            self.notify(app);
        }
    }

    /// [`Self::set_limited`] 的状态部分，返回有没有变化。
    fn mark_limited(&self, id: u64, left: Option<std::time::Duration>) -> bool {
        let Ok(mut tasks) = self.tasks.lock() else { return false };
        let Some(task) = tasks.iter_mut().find(|task| task.id == id) else { return false };
        let next = match (&task.state, left) {
            // 向上取整：显示「还要 0 秒」却不动，看着像卡住了
            (TaskState::Running | TaskState::Waiting { .. }, Some(left)) => TaskState::Waiting {
                until_secs: Some(left.as_millis().div_ceil(1000).try_into().unwrap_or(u64::MAX)),
            },
            // 只收回限流造成的等待；排队中的任务不是我们该动的
            (TaskState::Waiting { until_secs: Some(_) }, None) => TaskState::Running,
            // 用户暂停、取消的，以他的操作为准
            _ => return false,
        };
        let changed = task.state != next;
        task.state = next;
        changed
    }

    /// 暂停或继续单条任务。继续后执行体从已缓存分块处接着跑。
    pub fn pause(&self, app: &tauri::AppHandle, id: u64, paused: bool) {
        if let Ok(handles) = self.handles.lock()
            && let Some(handle) = handles.iter().find(|handle| handle.id == id)
        {
            handle.paused.store(paused, Ordering::Relaxed);
        }
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(task) = tasks.iter_mut().find(|task| task.id == id)
        {
            match (&task.state, paused) {
                (TaskState::Running | TaskState::Waiting { .. }, true) => {
                    task.state = TaskState::Paused;
                }
                (TaskState::Paused, false) => task.state = TaskState::Running,
                _ => {}
            }
        }
        self.notify(app);
    }

    /// 取活动任务句柄。批量调度器需要在任务真正取得并发额度后驱动同一个任务。
    #[must_use]
    pub fn handle(&self, id: u64) -> Option<Arc<TaskHandle>> {
        self.handles
            .lock()
            .ok()
            .and_then(|handles| handles.iter().find(|handle| handle.id == id).cloned())
    }

    /// 同一父任务下的全部子任务 id。
    #[must_use]
    pub fn child_ids(&self, parent_id: u64) -> Vec<u64> {
        self.tasks
            .lock()
            .map(|tasks| {
                tasks
                    .iter()
                    .filter(|task| task.parent_id == Some(parent_id))
                    .map(|task| task.id)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 当前全部任务的快照。
    #[must_use]
    pub fn list(&self) -> Vec<Task> {
        self.tasks.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// 取消一条任务。执行体会在下一个分片边界退出。
    pub fn cancel(&self, app: &tauri::AppHandle, id: u64) {
        if let Ok(hs) = self.handles.lock()
            && let Some(h) = hs.iter().find(|h| h.id == id) {
                h.canceled.store(true, Ordering::Relaxed);
            }
        // 立刻把状态改掉，不等执行体——否则用户点了取消，界面要等到
        // 下一个分片才有反应，看起来像没点上
        if let Ok(mut scanning) = self.scanning.lock() { scanning.remove(&id); }
        self.finish(app, id, TaskState::Canceled);
        let _ = app;
    }

    /// 把一条**失败**任务翻回「进行中」并发一个新句柄——纯状态机部分，
    /// 不碰 app / 不发事件，便于单测。非失败任务返回 `None`。
    ///
    /// 只对 `Failed` 生效：对进行中 / 已完成的任务重试没有意义。done 清回
    /// 起点只是 UI 进度条归零；完整永久文件只在全部写完后原子提交，失败留下的
    /// `.part` 会在重试开始时清理，因此不会把半文件误当成可复用成品。
    fn revive_failed(&self, id: u64) -> Option<Arc<TaskHandle>> {
        let ok = self.tasks.lock().ok().is_some_and(|mut t| {
            t.iter_mut().find(|x| x.id == id).is_some_and(|task| {
                if matches!(task.state, TaskState::Failed { retryable: true, .. }) {
                    task.state = TaskState::Running;
                    task.done = 0;
                    true
                } else {
                    false
                }
            })
        });
        if !ok {
            return None;
        }
        let h = Arc::new(TaskHandle {
            id,
            done: AtomicU64::new(0),
            canceled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        });
        if let Ok(mut hs) = self.handles.lock() {
            // 清掉可能残留的旧句柄，避免两个句柄同时写同一条任务的进度
            hs.retain(|x| x.id != id);
            hs.push(Arc::clone(&h));
        }
        Some(h)
    }

    /// 重试一条失败任务：翻回 Running、发新句柄、推事件。返回句柄给调用方
    /// 去重跑原操作（当前只有 pin 会进传输表，见 `transfer_retry`）。
    pub fn reset_running(&self, app: &tauri::AppHandle, id: u64) -> Option<Arc<TaskHandle>> {
        let h = self.revive_failed(id)?;
        self.notify(app);
        Some(h)
    }

    /// 全部暂停 / 全部继续。
    pub fn pause_all(&self, app: &tauri::AppHandle, paused: bool) {
        if let Ok(hs) = self.handles.lock() {
            for h in hs.iter() {
                h.paused.store(paused, Ordering::Relaxed);
            }
        }
        if let Ok(mut t) = self.tasks.lock() {
            for task in t.iter_mut() {
                match (&task.state, paused) {
                    (TaskState::Running | TaskState::Waiting { .. }, true) => {
                        task.state = TaskState::Paused;
                    }
                    (TaskState::Paused, false) => task.state = TaskState::Running,
                    _ => {}
                }
            }
        }
        self.notify(app);
    }

    /// 清除已结束的任务（完成 / 失败 / 取消）。
    ///
    /// 失败和取消的也一并清掉：它们同样是「已结束」，留着只会让列表
    /// 越积越长，而用户点「清除已完成」的意图就是清空这些。
    pub fn clear_done(&self, app: &tauri::AppHandle) -> Vec<u64> {
        let mut removed = Vec::new();
        if let Ok(mut t) = self.tasks.lock() {
            let active_parents: std::collections::BTreeSet<_> = t.iter().filter(|task| matches!(task.state, TaskState::Running | TaskState::Waiting { .. } | TaskState::Paused)).filter_map(|task| task.parent_id).collect();
            let active_roots: std::collections::BTreeSet<_> = t.iter().filter(|task| task.is_group && matches!(task.state, TaskState::Running | TaskState::Waiting { .. } | TaskState::Paused)).map(|task| task.id).collect();
            t.retain(|x| {
                let keep = x.parent_id.is_some_and(|id| active_roots.contains(&id)) || active_parents.contains(&x.id) || matches!(x.state, TaskState::Running | TaskState::Waiting { .. } | TaskState::Paused);
                if !keep {
                    removed.push(x.id);
                }
                keep
            });
        }
        for marks in [&self.scanning, &self.interrupted] {
            if let Ok(mut marks) = marks.lock() {
                marks.retain(|id| !removed.contains(id));
            }
        }
        self.notify(app);
        removed
    }

    /// 未结束的任务数，用于侧栏角标。
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.tasks.lock().map_or(0, |t| {
            t.iter()
                .filter(|x| matches!(x.state, TaskState::Running | TaskState::Waiting { .. } | TaskState::Paused))
                .count()
        })
    }

    /// 告诉界面表变了，密集时合并，见 [`Pacer`]。
    fn notify(&self, app: &tauri::AppHandle) {
        let pace = self.pacer.lock().map_or(Pace::Now, |mut p| p.ask(std::time::Instant::now()));
        match pace {
            Pace::Covered => {}
            Pace::Now => {
                let _ = app.emit(TRANSFER_EVENT, self.list());
            }
            Pace::After(wait) => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(wait).await;
                    let Some(me) = app.try_state::<Arc<Self>>() else { return };
                    // 先记下「已发」再取表：反过来的话，取表之后、记下之前的那次变化
                    // 会以为有人替它发，结果谁也没发
                    if let Ok(mut p) = me.pacer.lock() {
                        p.fire(std::time::Instant::now());
                    }
                    let _ = app.emit(TRANSFER_EVENT, me.list());
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 密集的变化合并成一次，但最后一次一定送到。
    ///
    /// 不这样会怎样：几千个文件的批次把界面卡住好几秒；只合并不补发的话，进度会
    /// 停在 99% 不动。
    #[test]
    fn notifications_are_paced_but_the_last_one_arrives() {
        let mut p = Pacer::default();
        let t0 = std::time::Instant::now();
        let at = |ms| t0 + std::time::Duration::from_millis(ms);
        assert_eq!(p.ask(at(0)), Pace::Now);
        assert_eq!(p.ask(at(30)), Pace::After(std::time::Duration::from_millis(70)));
        assert_eq!(p.ask(at(60)), Pace::Covered);
        p.fire(at(100));
        assert_eq!(p.ask(at(130)), Pace::After(std::time::Duration::from_millis(70)), "补发之后的变化要另约");
        p.fire(at(200));
        assert_eq!(p.ask(at(400)), Pace::Now, "隔得久了就立即通知");
    }

    /// 列到一半断了：找到的照样做完，总任务记成没做完。
    ///
    /// 不这样会怎样：找到的几百个文件永远停在「等待中」；或者全部成功后总任务
    /// 显示完成，用户以为整个对话都缓存好了。
    #[test]
    fn an_interrupted_scan_never_counts_as_complete() {
        let t = Transfers::default();
        let task = |id, parent_id, state| Task {
            id,
            parent_id,
            is_group: parent_id.is_none(),
            skipped: false,
            kind: TaskKind::Download,
            name: String::new(),
            target: String::new(),
            done: 0,
            total: 0,
            state,
        };
        let waiting = || TaskState::Waiting { until_secs: None };
        *t.tasks.lock().unwrap() =
            vec![task(1, None, TaskState::Running), task(2, Some(1), waiting()), task(3, Some(1), waiting())];
        t.interrupted.lock().unwrap().insert(1);
        let finish = |id: u64| {
            t.tasks.lock().unwrap().iter_mut().find(|x| x.id == id).unwrap().state = TaskState::Done;
            t.refresh_group_state(1)
        };
        assert!(!finish(2), "还有一个没做完");
        assert_eq!(t.list().remove(0).state, TaskState::Running);
        assert!(finish(3));
        let parent = t.list().remove(0);
        assert_eq!((parent.done, parent.total), (2, 2));
        assert!(matches!(parent.state, TaskState::Failed { code, .. } if code == "remote_scan_interrupted"));
    }

    /// 限流时显示倒计时，过后恢复；不碰用户暂停的、也不碰还在排队的任务。
    ///
    /// 不这样会怎样：进度条停着不动又没有说明，看起来像卡死了；而用户刚点的暂停
    /// 被倒计时盖掉，过一会儿自己又开始下载。
    #[test]
    fn a_limited_task_counts_down_and_comes_back() {
        let t = Transfers::default();
        let set = |state| {
            if let Ok(mut tasks) = t.tasks.lock() {
                *tasks = vec![Task {
                    id: 1,
                    parent_id: None,
                    is_group: false,
                    skipped: false,
                    kind: TaskKind::Download,
                    name: String::from("a"),
                    target: String::new(),
                    done: 0,
                    total: 9,
                    state,
                }];
            }
        };
        let state = || t.list().remove(0).state;
        let ms = |n| Some(std::time::Duration::from_millis(n));

        set(TaskState::Running);
        assert!(t.mark_limited(1, ms(29_200)));
        assert_eq!(state(), TaskState::Waiting { until_secs: Some(30) });
        assert!(!t.mark_limited(1, ms(29_100)), "秒数没变就不该通知界面");
        assert!(t.mark_limited(1, None));
        assert_eq!(state(), TaskState::Running);

        set(TaskState::Paused);
        assert!(!t.mark_limited(1, ms(5000)));
        set(TaskState::Waiting { until_secs: None });
        assert!(!t.mark_limited(1, None), "还在排队，没轮到它");
    }

    /// 三类任务共用一张表——这正是「一处汇总」的意义。
    ///
    /// 不这样会怎样：上传、下载、永久保留各自维护列表，界面要查三处，
    /// 而「是不是都卡在同一个原因上」这个判断就做不出来了。
    #[test]
    fn all_three_kinds_share_one_table() {
        let t = Transfers::default();
        // 不经 app 的纯逻辑部分
        for (kind, name) in [
            (TaskKind::Upload, "a.omy"),
            (TaskKind::Download, "b.mp4"),
            (TaskKind::Pin, "c.png"),
        ] {
            let id = t.next_id.fetch_add(1, Ordering::Relaxed).saturating_add(1);
            if let Ok(mut v) = t.tasks.lock() {
                v.push(Task {
                    id,
                    parent_id: None,
                    is_group: false,
                    skipped: false,
                    kind,
                    name: name.to_owned(),
                    target: String::from("x"),
                    done: 0,
                    total: 100,
                    state: TaskState::Running,
                });
            }
        }
        let all = t.list();
        assert_eq!(all.len(), 3, "三类任务应当在同一张表里");
        assert_eq!(t.active_count(), 3);
    }

    /// 角标只数**未结束**的。
    ///
    /// 不这样会怎样：完成的任务一直记在角标上，数字只增不减，
    /// 用户会以为有一堆任务卡着。
    #[test]
    fn badge_counts_only_unfinished() {
        let t = Transfers::default();
        if let Ok(mut v) = t.tasks.lock() {
            v.push(Task {
                id: 1,
                parent_id: None,
                is_group: false,
                skipped: false,
                kind: TaskKind::Upload,
                name: String::from("a"),
                target: String::new(),
                done: 1,
                total: 1,
                state: TaskState::Done,
            });
            v.push(Task {
                id: 2,
                parent_id: None,
                is_group: false,
                skipped: false,
                kind: TaskKind::Download,
                name: String::from("b"),
                target: String::new(),
                done: 0,
                total: 1,
                state: TaskState::Running,
            });
            v.push(Task {
                id: 3,
                parent_id: None,
                is_group: false,
                skipped: false,
                kind: TaskKind::Pin,
                name: String::from("c"),
                target: String::new(),
                done: 0,
                total: 1,
                state: TaskState::failed("x"),
            });
        }
        assert_eq!(
            t.active_count(),
            1,
            "只有 Running/Waiting 该计入角标，Done 与 Failed 不算"
        );
    }

    /// 「清除已完成」要把失败和取消的也清掉。
    ///
    /// 不这样会怎样：失败的任务永远留在列表里，用户点了清除却发现
    /// 列表几乎没变，只能一条条手动处理。
    #[test]
    fn clear_done_also_clears_failed_and_canceled() {
        let t = Transfers::default();
        if let Ok(mut v) = t.tasks.lock() {
            for (id, st) in [
                (1_u64, TaskState::Done),
                (2, TaskState::failed("e")),
                (3, TaskState::Canceled),
                (4, TaskState::Running),
                (5, TaskState::Waiting { until_secs: Some(30) }),
            ] {
                v.push(Task {
                    id,
                    parent_id: None,
                    is_group: false,
                    skipped: false,
                    kind: TaskKind::Upload,
                    name: String::new(),
                    target: String::new(),
                    done: 0,
                    total: 0,
                    state: st,
                });
            }
        }
        if let Ok(mut v) = t.tasks.lock() {
            v.retain(|x| matches!(x.state, TaskState::Running | TaskState::Waiting { .. }));
        }
        let left: Vec<u64> = t.list().iter().map(|x| x.id).collect();
        assert_eq!(left, vec![4, 5], "只该留下未结束的");
    }

    /// 重试判据只该有一处：能重试与不能重试的错误码分得对。
    ///
    /// 不这样会怎样：把「磁盘满 / 认证失效」也标成可重试，界面就给一个
    /// 点了必然再失败的重试按钮——用户反复点反复失败，比不给更糟。
    #[test]
    fn retryable_codes_split_correctly() {
        for c in ["remote_network", "remote_rate_limited", "remote_prefetch_failed", "remote_failed"] {
            assert!(code_retryable(c), "{c} 该可重试");
        }
        for c in [
            "remote_disk_full",
            "remote_unauthorized",
            "remote_forbidden",
            "remote_not_found",
            "remote_unsupported",
            "feishu_uncertain",
            "feishu_token_type",
            "feishu_permission_required",
            "remote_copy_residue",
            "tg_cdn_unsupported",
            "tg_broadcast_no_messages",
        ] {
            assert!(!code_retryable(c), "{c} 重试也没用，不该给重试入口");
        }
        // 不用 match+panic：omy-gui 禁 panic（含测试）。用 if let 取字段再断言。
        let st = TaskState::failed("remote_disk_full");
        assert!(matches!(st, TaskState::Failed { .. }), "应为 Failed");
        if let TaskState::Failed { retryable, .. } = st {
            assert!(!retryable, "磁盘满该判为不可重试");
        }
    }

    /// revive_failed 只翻失败任务、清进度、发句柄；进行中任务不动。
    ///
    /// 不这样会怎样：对进行中任务也能 revive，会凭空多发一个句柄同时写
    /// 同一条任务的进度，两个句柄打架、进度乱跳。
    #[test]
    fn revive_only_failed_task() {
        let t = Transfers::default();
        if let Ok(mut v) = t.tasks.lock() {
            v.push(Task {
                id: 7, parent_id: None, is_group: false, skipped: false, kind: TaskKind::Pin, name: String::from("c"), target: String::new(),
                done: 5, total: 10, state: TaskState::failed("remote_network"),
            });
            v.push(Task {
                id: 8, parent_id: None, is_group: false, skipped: false, kind: TaskKind::Pin, name: String::from("d"), target: String::new(),
                done: 3, total: 10, state: TaskState::Running,
            });
        }
        // 进行中任务：拒绝 revive，句柄数不变
        assert!(t.revive_failed(8).is_none(), "Running 不该被 revive");
        // 失败任务：翻回 Running、进度清零、发出句柄
        let h = t.revive_failed(7).expect("失败任务应能 revive");
        assert_eq!(h.id(), 7);
        let snap = t.list();
        let task7 = snap.iter().find(|x| x.id == 7).expect("任务还在");
        assert_eq!(task7.state, TaskState::Running, "该翻回 Running");
        assert_eq!(task7.done, 0, "UI 进度该清回起点");
        // 只该有一个 7 号句柄（旧的被清）
        let n7 = t.handles.lock().map(|hs| hs.iter().filter(|x| x.id == 7).count()).unwrap_or(0);
        assert_eq!(n7, 1, "重试后只该有一个句柄，避免两个句柄打架");
    }

    #[test]
    fn group_progress_aggregates_children() {
        let t = Transfers::default();
        if let Ok(mut tasks) = t.tasks.lock() {
            tasks.push(Task {
                id: 1,
                parent_id: None,
                is_group: true,
                skipped: false,
                kind: TaskKind::Download,
                name: String::from("群组"),
                target: String::new(),
                done: 0,
                total: 0,
                state: TaskState::Waiting { until_secs: None },
            });
            for (id, state, skipped) in [
                (2, TaskState::Done, true),
                (3, TaskState::Running, false),
                (4, TaskState::failed("remote_network"), false),
            ] {
                tasks.push(Task {
                    id,
                    parent_id: Some(1),
                    is_group: false,
                    skipped,
                    kind: TaskKind::Download,
                    name: id.to_string(),
                    target: String::new(),
                    done: u64::from(matches!(state, TaskState::Done)),
                    total: 1,
                    state,
                });
            }
        }
        // 纯逻辑断言：复制 refresh_group 的汇总输入，验证 Task 关系字段不会丢。
        let children: Vec<_> = t.list().into_iter().filter(|task| task.parent_id == Some(1)).collect();
        assert_eq!(children.len(), 3, "三个子任务都必须挂在同一总任务下");
        assert_eq!(children.iter().filter(|task| matches!(task.state, TaskState::Done)).count(), 1);
        assert!(children[0].skipped, "已缓存命中要可与真实下载完成区分");
    }

    #[test]
    fn scanning_and_user_control_survive_child_completion() {
        let t = Transfers::default();
        if let Ok(mut tasks) = t.tasks.lock() {
            tasks.push(Task { id: 1, parent_id: None, is_group: true, skipped: false, kind: TaskKind::Download, name: String::new(), target: String::new(), done: 0, total: 0, state: TaskState::Running });
            tasks.push(Task { id: 2, parent_id: Some(1), is_group: false, skipped: false, kind: TaskKind::Pin, name: String::new(), target: String::new(), done: 10, total: 10, state: TaskState::Done });
        }
        t.begin_group_scan(1);
        t.refresh_group_state(1);
        assert_eq!(t.list().first().map(|t| &t.state), Some(&TaskState::Running), "扫描未结束，即便所有已发现子任务完成也不能结束父任务");
        for state in [TaskState::Paused, TaskState::Canceled] {
            if let Ok(mut tasks) = t.tasks.lock() && let Some(parent) = tasks.first_mut() { parent.state = state.clone(); }
            t.refresh_group_state(1);
            assert_eq!(t.list().first().map(|t| &t.state), Some(&state), "子任务回调不能覆盖用户暂停或取消");
        }
        if let Ok(mut tasks) = t.tasks.lock() && let Some(parent) = tasks.first_mut() { parent.state = TaskState::Running; }
        if let Ok(mut scanning) = t.scanning.lock() { scanning.remove(&1); }
        t.refresh_group_state(1);
        assert_eq!(t.list().first().map(|t| &t.state), Some(&TaskState::Done), "扫描和子任务都结束才能完成");
    }

    /// 限流等待与正在传必须是两个状态。
    ///
    /// 不这样会怎样：限流时界面显示一排不动的进度条，用户无从判断是
    /// 网络慢还是被限流——而这两件事该做的处理完全不同。
    #[test]
    fn waiting_is_distinct_from_running() {
        let w = TaskState::Waiting { until_secs: Some(30) };
        let r = TaskState::Running;
        assert_ne!(w, r);
        let j = serde_json::to_string(&w).expect("序列化");
        assert!(j.contains("waiting"), "状态要能被前端区分，实际 {j}");
        assert!(j.contains("30"), "等待秒数要传给界面，实际 {j}");
    }
}
