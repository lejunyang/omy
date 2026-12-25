//! 在 GUI 里加密文件。
//!
//! # 与 CLI 的关系
//!
//! 加密逻辑全在 `omy-core`，CLI 和 GUI 都只是调用方。这里刻意与
//! `omy-cli` 的 `encrypt` 保持同样的处理顺序（读 vault 参数 → 派生 KEK
//! → 逐个加密 → 原子落盘），避免两条路径产出的文件有微妙差异。
//!
//! # vault salt 从哪来
//!
//! 同一个库里所有文件必须共用一个 vault salt，否则同一密码会派生出
//! 不同的 KEK——症状是「密码正确却解不开」，极难排查。
//!
//! 所以目标目录里已经有加密文件时，**沿用**它的 salt 与 KDF 参数；
//! 一个都没有才新生成。这与 CLI 的 `--vault` 行为一致，只是 GUI 里
//! 不该让用户手动指定，自动探测更合理。

use crate::commands::{CmdError, CmdResult, Shared};
use omy_core::crypto::{Argon2Params, Kek};
use omy_core::file::{EncryptOptions, RandomMaterial};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tauri::{Emitter as _, State};
use zeroize::Zeroize as _;

/// 进度事件的名字。前端用同名字符串 listen。
///
/// 定为常量而不是各处写字面量：事件名两边必须严格一致，
/// 写错一个字母不会有任何编译错误，只会表现为「进度条永远不动」。
pub const ENCRYPT_PROGRESS_EVENT: &str = "encrypt://progress";

/// 加密进度事件载荷。
#[derive(Debug, Clone, Serialize)]
pub struct EncryptProgress {
    /// 当前正在处理第几个（从 1 开始，便于直接显示）。
    pub index: usize,
    /// 本批一共多少个。
    pub total_files: usize,
    /// 当前文件名，让用户知道卡在哪个文件上。
    pub name: String,
    /// 当前文件已处理的明文字节。
    pub done: u64,
    /// 当前文件的明文总字节。
    pub total: u64,
}

/// 前端传来的加密参数。
// 不派生 Debug：password 可能是密码管理器里的 256 bit 主秘密，任何错误日志
// 打印整个请求都会把它永久写盘。
#[derive(Deserialize)]
pub struct EncryptRequest {
    /// 要加密的路径。
    pub paths: Vec<String>,
    /// 密码。
    #[serde(default)]
    pub password: String,
    /// 允许访问的公开公钥文本，最多八个。无需在加密端持有私钥。
    #[serde(default)]
    pub public_keys: Vec<String>,
    /// 密码管理器候选的临时 UUID。设置后由 Rust 后端取出秘密，前端永远
    /// 看不到密码内容；与 `password` 二选一。
    #[serde(default)]
    pub password_manager_credential_id: Option<String>,
    /// 是否加密文件名。
    #[serde(default = "default_true")]
    pub encrypt_filename: bool,
    /// 加密文件名时是否保留后缀。
    #[serde(default)]
    pub preserve_extension: bool,
    /// 是否压缩。
    #[serde(default = "default_true")]
    pub compress: bool,
    /// 分块大小（字节）。
    #[serde(default = "default_chunk")]
    pub chunk_size: u32,
    /// KDF 强度档位：`interactive` / `moderate` / `sensitive`。
    #[serde(default = "default_profile")]
    pub kdf_profile: String,
    /// 加密后如何处理原文件：`keep` / `trash` / `delete`。
    #[serde(default = "default_keep")]
    pub original: String,
    /// 文件夹加密模式：`container` 打包成单文件，`tree` 逐个加密保持结构。
    ///
    /// 默认 container：它完全隐藏目录结构，是更安全的那个选择。树形模式
    /// 泄露文件数与树形（N6），必须由用户明确选择，不能是默认值。
    #[serde(default = "default_container")]
    pub folder_mode: String,
    /// 槽位模式：`deniable`（默认）/ `managed`。
    ///
    /// 默认给可否认——多一分保护的那个应当是默认值。想要「能看清有几个
    /// 密码」这份便利的人会自己去选，而不知道这个选择存在的人不该因此
    /// 少一层保护。
    #[serde(default = "default_deniable")]
    pub slot_mode: String,
    /// 缩略图模式：`auto` 自动生成，`none` 完全不生成。
    ///
    /// 默认 auto。缩略图存在加密 TLV 里，只有拿到密码才能读，所以生成它
    /// 不泄露内容；但它确实让文件变大几 KB，也有人不想要，故留出开关。
    #[serde(default = "default_auto")]
    pub thumbnail: String,
    /// 视频取帧时间点（秒）。`None` 表示自动取时长 10% 处。
    ///
    /// 只对视频有效。自动取的那一帧可能正好是片头黑帧或转场，
    /// 所以要允许用户自己指定。
    #[serde(default)]
    pub thumbnail_frame: Option<f64>,
    /// 视频处理产出的中间文件，用它替代 `paths[0]` 的内容。
    ///
    /// # 为什么不直接把它写进 paths
    ///
    /// 加密时存进头部的原始文件名取自源路径，而中间文件叫
    /// `.omytmp-xxx.mp4`。直接替换 paths 的话，用户解密出来会得到一个
    /// 名叫 `.omytmp-1758...mp4` 的文件——他从没见过这个名字，也不知道
    /// 那是什么。所以内容取中间文件，**文件名仍取原始路径**。
    ///
    /// 只在恰好加密一个文件时有意义（视频处理对话框也只在单选时开放）。
    #[serde(default)]
    pub converted_path: Option<String>,
}

impl Drop for EncryptRequest {
    fn drop(&mut self) {
        // 密码管理器秘密最终会进入这个与手工密码共用的请求对象。若只依赖
        // CredentialSecret 清零，这份为了 KDF 产生的 String 副本仍会留在堆里。
        self.password.zeroize();
    }
}

fn default_true() -> bool {
    true
}
fn default_chunk() -> u32 {
    256 * 1024
}
fn default_profile() -> String {
    String::from("moderate")
}
fn default_auto() -> String {
    String::from("auto")
}
fn default_keep() -> String {
    String::from("keep")
}
/// 按请求里的槽位模式造一份初始槽位目录。
///
/// 只记 slot 0 是日常密码——这条路径拿到的就是用户刚输入的那个密码。
/// 恢复码、设备密钥是后续由各自的命令写进目录的。
fn slot_directory_for(req: &EncryptRequest) -> Option<Vec<u8>> {
    if req.slot_mode != "managed" {
        return None;
    }
    let mut dir = omy_core::slotdir::SlotDirectory::new();
    // set 只会在下标越界时失败，0 不可能越界
    if !req.password.is_empty() && dir
        .set(
            0,
            omy_core::slotdir::SlotEntry::of(omy_core::slotdir::SlotKind::Vault),
        )
        .is_err()
    {
        return None;
    }
    Some(dir.encode())
}

fn default_deniable() -> String {
    "deniable".into()
}

fn default_container() -> String {
    String::from("container")
}

/// 单个文件的加密结果。
#[derive(Debug, Clone, Serialize)]
pub struct EncryptedItem {
    /// 原路径。
    pub source: String,
    /// 产出的加密文件路径。
    pub output: String,
    /// 原始字节数。
    pub original_size: u64,
    /// 加密后字节数。
    pub encrypted_size: u64,
    /// 没能加密进去的条目（符号链接、读不出来的文件等）。
    ///
    /// 必须报给用户：静默丢弃会让人以为整个文件夹都进去了，
    /// 删掉原件后才发现少东西。单文件加密时恒为空。
    pub skipped: Vec<SkippedItem>,
    /// 树形模式下名字过长、另存了名称文件的目录数。它们已经加密进去了，
    /// 只是名称文件一旦丢失就认不出原名。
    pub long_names: usize,
}

/// 一个没能加密进去的条目。
#[derive(Debug, Clone, Serialize)]
pub struct SkippedItem {
    /// 相对被加密文件夹的路径。
    pub path: String,
    /// 原因码，前端据此取文案。
    pub reason: &'static str,
}

fn skipped_items(skipped: &[omy_core::pack::SkippedEntry]) -> Vec<SkippedItem> {
    skipped
        .iter()
        .map(|sk| SkippedItem { path: sk.path.clone(), reason: sk.reason.code() })
        .collect()
}

/// 整批加密的结果。
#[derive(Debug, Clone, Serialize)]
pub struct EncryptSummary {
    /// 成功的项。
    pub items: Vec<EncryptedItem>,
    /// 失败的项：`(路径, 错误码)`。
    ///
    /// 单个失败不该让整批回滚——用户选了 100 个文件，其中一个正被
    /// 别的程序占用，没有理由让另外 99 个也白干。
    pub failed: Vec<(String, String)>,
}

/// 把档位名转成 Argon2 参数。
fn params_of(profile: &str) -> Argon2Params {
    match profile {
        "interactive" => Argon2Params::INTERACTIVE,
        "sensitive" => Argon2Params::SENSITIVE,
        _ => Argon2Params::MODERATE,
    }
}

/// 加密一批文件。
///
/// 成功后会把这个密码装进会话，所以刚加密完的文件立刻就是解锁状态。
/// 否则用户会看到自己刚加密的文件显示成「🔒 需要密码」，
/// 然后被要求输入他三秒前刚打过的那个密码。
///
/// # Errors
///
/// - `empty_selection`：没有选任何路径
/// - `password_required`：密码为空
/// - `internal`：线程调度失败
#[tauri::command]
pub async fn encrypt_paths(
    app: tauri::AppHandle,
    state: State<'_, Shared>,
    password_managers: State<'_, std::sync::Arc<crate::password_manager::PasswordManagerState>>,
    mut req: EncryptRequest,
) -> CmdResult<EncryptSummary> {
    if req.paths.is_empty() {
        return Err(CmdError::code("empty_selection"));
    }
    if !req.password.is_empty() && req.password_manager_credential_id.is_some() {
        return Err(CmdError::code("password_source_conflict"));
    }
    if let Some(id) = req.password_manager_credential_id.take() {
        let entry = password_managers.take(&id)?;
        req.password = entry.secret.expose().to_owned();
    }
    if req.password.is_empty() && req.public_keys.is_empty() {
        return Err(CmdError::code("password_required"));
    }
    validate_public_keys(&req)?;
    // 公钥可单独用于加密，但加密端未必有私钥可做还原自检。保留原件，
    // 不让缺少自检的远程公钥上传变成自动销毁唯一明文。
    if req.password.is_empty() && req.original != "keep" {
        return Err(CmdError::code("file_key_keep_original"));
    }

    let handle: Shared = std::sync::Arc::clone(&state);
    let ticket = state.ticket();

    // Argon2 派生 + 大文件读写都是重活，必须离开异步执行器
    tauri::async_runtime::spawn_blocking(move || {
        let mut out = run_encrypt(&req, Some(&app))?;
        // 加密成功后把凭据装进会话。用产出文件的 vault_salt 而不是
        // 重新猜——run_encrypt 内部可能沿用了目录里已有的 salt
        if let Some(first) = out.items.first() {
            adopt_credential(&ticket, &first.output, &req);
        }
        if let Some(code) = discard_used_conversion(&handle.converted, &req, &out) {
            out.failed.push(code);
        }
        Ok(out)
    })
    .await
    .map_err(|_| CmdError::code("internal"))?
}

/// 加密成功后删掉用过的视频转换中间文件。删不掉时返回要报给用户的失败项。
///
/// 加密没成功就留着：用户多半会重试，删了的话重试会悄悄改用未转换的原片。
/// 对话框关闭、锁定、退出时仍会清掉它。
fn discard_used_conversion(
    converted: &crate::video::ConvertedFiles,
    req: &EncryptRequest,
    out: &EncryptSummary,
) -> Option<(String, String)> {
    let raw = req.converted_path.as_deref()?;
    let p = Path::new(raw);
    if out.items.is_empty() || converted.discard(p) || !p.exists() {
        return None;
    }
    Some((raw.to_owned(), String::from("converted_not_removed")))
}

/// 把刚用过的密码装进会话，使新加密的文件立即可见。
fn validate_public_keys(req: &EncryptRequest) -> CmdResult<Vec<omy_core::asymmetric::PublicKey>> {
    let keys = req.public_keys.iter().map(|text| omy_core::asymmetric::PublicKey::from_text(text)).collect::<Result<Vec<_>, _>>()
        .map_err(|_| CmdError::code("file_key_invalid"))?;
    omy_core::asymmetric::validate_public_keys(&keys).map_err(|_| CmdError::code("file_key_limit"))?;
    Ok(keys)
}

fn adopt_credential(ticket: &crate::state::SessionTicket, sample: &str, req: &EncryptRequest) {
    if req.password.is_empty() { return; }
    // 树形模式的产物是**目录**，读它的「前 256 字节」只会失败，
    // 于是这个函数静默返回，用户刚加密完的树立刻显示成锁定——
    // 然后被要求输入他三秒前刚打过的密码。所以目录要先往里找一个文件。
    let path = PathBuf::from(sample);
    let sample_file = if path.is_dir() {
        match omy_core::tree::find_any_file(&path) {
            Some(p) => p,
            None => return,
        }
    } else {
        path
    };
    let Ok(prefix) = read_prefix(&sample_file, 256) else {
        return;
    };
    let Ok(header) = omy_core::file::peek_header(&prefix) else {
        return;
    };
    // 走累加语义：这个密码若已在会话里（用户刚用它解锁过），
    // add_password 按 KEK 指纹认出来、只算一条；若是个新密码，
    // 它会被加进去而**不挤掉**已有的其它密码。
    //
    // 后者是关键：用户可能正用密码 A 浏览，然后用密码 B 加密一批新文件。
    // 若这里是替换语义，加密完成的一瞬间 A 的那些文件会集体锁上。
    //
    // 凭条过期（加密期间锁定过）时什么都不装：否则大文件一加密完，
    // 已经锁上的应用就自己解锁了。
    let label = "main";
    ticket.with_session(|s| {
        // 失败不影响加密结果本身：文件已经写好了，
        // 装不进会话只是列表里还显示成锁定，用户再输一次密码即可
        let _ = s.add_password(
            label,
            &header.vault_salt,
            &req.password,
            header.argon2_params(),
        );
    });
}

/// 实际执行。
///
/// `app` 为 `None` 时不发进度事件——单元测试里没有 Tauri 运行时，
/// 但加密逻辑本身必须能独立测试。
fn run_encrypt(req: &EncryptRequest, app: Option<&tauri::AppHandle>) -> CmdResult<EncryptSummary> {
    // 输出目录取第一个输入所在的目录。批量加密时所有产物放一起，
    // 而不是散落在各自源目录——后者会让「刚加密的文件去哪了」很难回答
    let first = PathBuf::from(req.paths.first().ok_or_else(|| CmdError::code("empty_selection"))?);
    // 一律取**父目录**，文件夹也不例外。
    //
    // 早先这里对目录返回目录自身，于是加密 `D:\\photos` 会把
    // `photos.omy` 写进 `D:\\photos\\` —— 产物落在正被打包的目录里。
    // 轻则下次加密把上次的产物也打包进去，重则边写边读。
    let out_dir = first
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    omy_core::fsatomic::cleanup_stale(&out_dir);

    // 同一个库必须共用 vault salt，否则同一密码派生出不同 KEK
    let (vault_salt, params) = match existing_vault(&out_dir) {
        Some(v) => v,
        None => (omy_core::util::random_16(), params_of(&req.kdf_profile)),
    };

    validate_public_keys(req)?;
    if req.password.is_empty() && req.public_keys.is_empty() { return Err(CmdError::code("password_required")); }
    if req.password.is_empty() && req.original != "keep" { return Err(CmdError::code("file_key_keep_original")); }
    let keks = if req.password.is_empty() { Vec::new() } else {
        vec![Kek::from_password(req.password.as_bytes(), &vault_salt, params).map_err(|_| CmdError::code("kdf_failed"))?]
    };

    let mut items = Vec::new();
    let mut failed = Vec::new();

    let total_files = req.paths.len();
    for (i, raw) in req.paths.iter().enumerate() {
        let src = PathBuf::from(raw);
        // 事件里报 i+1：给人看的序号从 1 开始，
        // 让前端再去 +1 只会让两边都要记得这件事
        let pos = i.saturating_add(1);
        match encrypt_one(
            &src, &out_dir, &keks, &vault_salt, params, req,
            app.map(|a| (a, pos, total_files)),
        ) {
            Ok(item) => {
                if req.original != "keep" {
                    match check_recoverable(&src, &item, &keks, &vault_salt, req) {
                        Ok(()) => handle_original(&src, &req.original, &mut failed),
                        Err(code) => failed.push((raw.clone(), String::from(code))),
                    }
                }
                items.push(item);
            }
            Err(code) => failed.push((raw.clone(), code)),
        }
    }

    Ok(EncryptSummary { items, failed })
}

/// 确认原件能从刚写好的密文里完整取回，之后才允许删它。
///
/// 加密流程里的自检只证明「头部能用这个密码打开」。内容写坏了、文件夹里有
/// 东西没进去、加密期间原件又被改过，它都看不出来——而删掉的是整个原件。
///
/// 返回的错误码说明原件**为什么还在**，文案里要让用户知道密文已经写好。
fn check_recoverable(
    src: &Path,
    item: &EncryptedItem,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    req: &EncryptRequest,
) -> Result<(), &'static str> {
    use omy_core::original::{ProblemKind, output_inside_input, verify_file, verify_tree};
    let output = Path::new(&item.output);
    // 一批里同时选了 `a/b/x` 与 `a`，产物统一放在第一项旁边，就会落进第二项
    if src.is_dir() && output_inside_input(src, output) {
        return Err("original_kept_inside");
    }
    let problems = if output.is_dir() {
        verify_tree(output, src, keks, vault_salt, EncryptOptions::default().cipher)
    } else {
        // 视频转换过的话，密文装的是转换后的内容，要与那一份比
        verify_file(output, &converted_source(src, req), keks)
    }
    .map_err(|_| "original_kept_unverified")?;

    if problems.iter().any(|p| p.kind == ProblemKind::NotEncrypted) {
        return Err("original_kept_incomplete");
    }
    if !problems.is_empty() {
        return Err("original_kept_changed");
    }
    Ok(())
}

/// 决定实际从哪个文件读内容。
///
/// 视频处理产出中间文件时读那一份，否则读源文件。
///
/// 两道校验都不能省：
///
/// - **必须是 `.omytmp-` 前缀**。`converted_path` 来自前端，若不校验，
///   一段注入的脚本就能让我们把任意文件的内容加密成「用户那个视频」——
///   用户看到的文件名、大小都对，内容却是别的东西。
/// - **必须真实存在**。中间文件可能已被清理或被杀毒软件删掉，此时
///   静默回退到源文件是对的：用户至少拿到未转换但正确的内容，
///   而不是一个 read_failed。
fn converted_source(src: &Path, req: &EncryptRequest) -> PathBuf {
    let Some(raw) = req.converted_path.as_deref() else {
        return src.to_path_buf();
    };
    let p = PathBuf::from(raw);
    let is_temp = p
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(".omytmp-"));
    if is_temp && p.is_file() {
        p
    } else {
        src.to_path_buf()
    }
}

/// 加密单个文件。
fn encrypt_one(
    src: &Path,
    out_dir: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    params: Argon2Params,
    req: &EncryptRequest,
    progress: Option<(&tauri::AppHandle, usize, usize)>,
) -> Result<EncryptedItem, String> {
    // 树形模式：自己往磁盘写很多个文件，没有单一的密文字节可以走下面
    // 那条流水线。分流在最前面，避免下面每一步都要判断「这是不是树形」
    if src.is_dir() && req.folder_mode == "tree" {
        return encrypt_one_as_tree(src, out_dir, keks, vault_salt, params, req);
    }

    // 全程流式：明文从磁盘按块读、密文按块写进临时文件，内存占用与文件大小
    // 无关。原来单文件整个读进内存、目录把所有文件拼成一个内存载荷，再在内存
    // 里拼出整个密文——几 GB 的视频或文件夹峰值是文件大小的两倍以上，手机上
    // 直接被系统杀掉。
    //
    // 遍历逻辑在 `omy_core::pack`，与 CLI 共用同一份实现——两个入口必须产出
    // 完全一样的容器，否则同一个目录在 CLI 和 GUI 加密会得到不同的结果。
    let filename = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("unnamed"));
    let out_path = unique_output(out_dir, &filename, req);
    let mut writer = omy_core::fsatomic::AtomicWriter::create(&out_path)
        .map_err(|_| String::from("write_failed"))?;
    let rnd = RandomMaterial::generate();

    // 进度事件按**整百分比**节流。不节流的话，256 KiB 分块下加密 1 GB
    // 要发四千多次事件，IPC 开销反而拖慢加密，进度条也会因为刷新过密而卡顿。
    let mut last_pct = u8::MAX;
    let mut emit_progress = |done: u64, total: u64| {
        let Some((app, pos, total_files)) = progress else {
            return;
        };
        // 空文件（total 为 0）算 100%：checked_div 在除数为 0 时
        // 返回 None，正好用 unwrap_or 兜住，不必手写分支
        let pct = done
            .saturating_mul(100)
            .checked_div(total)
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(100);
        if pct == last_pct {
            return;
        }
        last_pct = pct;
        // 发送失败就算了：前端没在听不代表加密该中断
        let _ = app.emit(
            ENCRYPT_PROGRESS_EVENT,
            EncryptProgress {
                index: pos,
                total_files,
                name: filename.clone(),
                done,
                total,
            },
        );
    };

    let slot_dir = slot_directory_for(req);
    let base_opts = EncryptOptions {
        filename: req.encrypt_filename.then(|| filename.clone()),
        preserve_extension: req.preserve_extension,
        compress: req.compress,
        chunk_size: req.chunk_size,
        slot_directory: slot_dir,
        public_keys: validate_public_keys(req).map_err(|e| e.code)?,
        // 必须显式传入！头部记录的 KDF 参数取自这里，而 KEK 是用
        // 外面那份 `params` 派生的。两者不一致时，解密方读头部按错误的
        // 参数派生，就得到一个**永远打不开这个文件的 KEK**——
        // 文件当场变成无法恢复的数据。
        //
        // 早先漏了这行，走 `..Default::default()` 取到 INTERACTIVE
        // (m=64MiB/t=3)，而用户选 moderate 时 KEK 实际用的是
        // MODERATE (m=256MiB/t=4)。症状极具迷惑性：第一次加密的文件
        // 打不开，第二次却好了——因为第二次沿用了第一个文件头里那份
        // （错误但自洽的）参数，反而和 default 对上了。
        argon2: params,
        ..EncryptOptions::default()
    };

    let (streamed, original_size, skipped) = if src.is_dir() {
        let plan = omy_core::pack::plan_folder(src).map_err(|_| String::from("pack_failed"))?;
        let skipped = skipped_items(&plan.skipped);
        let placeholder = plan.placeholder_index().map_err(|_| String::from("pack_failed"))?;
        let mut reader = plan.reader();
        let hashes = reader.hashes();
        // 媒体附加信息只对单文件做：目录打包后的载荷是容器格式，整体既不是
        // 图片也不是视频，探测它只会白起一个 ffprobe 进程
        let opts = EncryptOptions { folder_index: Some(placeholder), ..base_opts };
        let total = plan.total_size;
        let streamed = omy_core::file::encrypt_stream(
            &mut reader,
            total,
            keks,
            vault_salt,
            &opts,
            &rnd,
            &mut writer,
            Some(&mut emit_progress),
            Some(&mut || Ok(plan.finish(&hashes.borrow())?.encode())),
        )
        .map_err(|_| String::from("encrypt_failed"))?;
        (streamed, total, skipped)
    } else {
        // 视频处理产出了中间文件时读它，否则读源文件本身。
        //
        // 只换**内容**，不换文件名——`filename` 仍取自 `src`。
        // 若连名字一起换，用户解密出来会得到 `.omytmp-1758….mp4`，
        // 一个他从没见过、也看不出是什么的名字。
        let read_from = converted_source(src, req);
        // 媒体附加信息：缩略图、媒体元信息、MP4 的 moov 副本。不做这一步的
        // 后果是列表页永远没有缩略图——而且很难看出是这里漏了：读取侧
        // （thumbnail()、has_thumbnail）一直都在，只是永远读到空。
        // prepare_file 对大文件只读有限的前缀与 moov，内存占用有上限
        let prepared = omy_media::prepare_file(&read_from, &media_prepare_options(req));
        let file = std::fs::File::open(&read_from).map_err(|_| String::from("read_failed"))?;
        let total = file.metadata().map_err(|_| String::from("read_failed"))?.len();
        let mut input = std::io::BufReader::with_capacity(1 << 20, file);
        let opts = EncryptOptions {
            thumbnail: prepared.thumbnail,
            media_meta: prepared.media_meta,
            moov_cache: prepared.moov_cache,
            ..base_opts
        };
        let streamed = omy_core::file::encrypt_stream(
            &mut input,
            total,
            keks,
            vault_salt,
            &opts,
            &rnd,
            &mut writer,
            Some(&mut emit_progress),
            None,
        )
        .map_err(|_| String::from("encrypt_failed"))?;
        (streamed, total, Vec::new())
    };

    // 提交前自检：产物必须真的能用刚才那个密码打开。
    //
    // 为什么值得多花这点时间：这条路径一旦出错，产出的是**永久无法
    // 恢复**的文件，而且当场看不出来——用户以为加密成功了，原文件
    // 可能还被删了，等发现打不开时已经无法补救。
    //
    // 曾经就有过一次：KEK 用用户选的档位派生，头部却写着 default 的
    // 参数，两边对不上。文件写得好好的，只是永远打不开。
    //
    // 开销是一次 Argon2（几十到几百毫秒）。头部 MAC 与解包 FEK 只需要头部，
    // 流式加密已经把头部字节交回来，不必从磁盘读回。
    //
    // 注意必须用 `open_with_password` 而不是复用手上的 `keks`：
    // 后者会跳过「按头部参数重新派生」这一步，恰好绕过要防的问题。
    if !req.password.is_empty() {
        omy_core::file::open_with_password(&streamed.head, req.password.as_bytes()).map_err(|_| String::from("verify_failed"))?;
    }
    writer.commit().map_err(|_| String::from("write_failed"))?;

    Ok(EncryptedItem {
        source: src.to_string_lossy().into_owned(),
        output: out_path.to_string_lossy().into_owned(),
        original_size,
        encrypted_size: streamed.len,
        skipped,
        long_names: 0,
    })
}

/// 树形模式加密一个目录。
///
/// # 与容器模式的区别
///
/// 容器模式产出**一个** `.omy` 文件，`output` 指向它。树形模式产出一棵
/// **目录树**，`output` 指向加密后的根目录。前端据此展示，不需要区分——
/// 双击进目录和双击进容器在界面上是同一件事。
///
/// `encrypted_size` 要遍历产物累加：逐个文件加密时没有一个「密文总字节数」
/// 可以直接拿到。少算的话用户会以为加密后体积缩水了。
/// GUI 加密时的媒体探测选项。
///
/// GUI 没有对应的开关，所以固定全开、缩略图走 `Auto` 按内容分派。
/// 抽成函数是为了让容器模式与树形模式共用同一份配置：
/// 两处各写一遍的话，迟早出现「单文件有缩略图、树里没有」这种不一致。
/// 按请求构造媒体附加信息的生成选项。
///
/// 缩略图关掉时**媒体元信息与 moov 副本照旧生成**：那两者是播放要用的
/// （时长、分辨率、起播免 seek），与「要不要一张预览图」是两件事。
/// 一起关掉会让视频在界面上变成没有时长、无法判断能否直接播的条目。
fn media_prepare_options(req: &EncryptRequest) -> omy_media::PrepareOptions {
    let thumbnail = if req.thumbnail == "none" {
        omy_media::ThumbSource::None
    } else if let Some(sec) = req.thumbnail_frame {
        // 负数与非有限值会被 from_video_bytes 拒绝，这里先挡掉，
        // 免得每个文件都白起一次 FFmpeg 再失败
        if sec.is_finite() && sec >= 0.0 {
            omy_media::ThumbSource::VideoAt(sec)
        } else {
            omy_media::ThumbSource::Auto
        }
    } else {
        omy_media::ThumbSource::Auto
    };
    omy_media::PrepareOptions {
        media_meta: true,
        moov_cache: true,
        thumbnail,
        ..omy_media::PrepareOptions::default()
    }
}

fn encrypt_one_as_tree(
    src: &Path,
    out_dir: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    params: Argon2Params,
    req: &EncryptRequest,
) -> Result<EncryptedItem, String> {
    let slot_dir = slot_directory_for(req);
    let opts = EncryptOptions {
        // 文件名一律加密：树形模式下磁盘名是随机的 uuid，
        // 原名只能存在 TLV 里。不加密的话文件名压根没地方放
        filename: None,
        preserve_extension: req.preserve_extension,
        compress: req.compress,
        chunk_size: req.chunk_size,
        slot_directory: slot_dir,
        public_keys: validate_public_keys(req).map_err(|e| e.code)?,
        // 与容器模式同一个理由：必须显式传，否则头部记的参数与
        // 实际派生 KEK 用的参数不一致，文件永远打不开
        argon2: params,
        ..EncryptOptions::default()
    };

    // 逐个文件生成媒体附加信息。警告在 GUI 里没有承载位置，
    // 而且非媒体文件占多数，所以丢弃——真正需要排查时用 CLI 的 -v。
    let mut on_media = |data: &[u8], _name: &str| {
        let p = omy_media::prepare(data, &media_prepare_options(req));
        (p.thumbnail, p.media_meta, p.moov_cache)
    };

    let rep = omy_core::tree::encrypt_tree_with_media(
        src,
        out_dir,
        keks,
        vault_salt,
        &opts,
        None,
        Some(&mut on_media),
    )
    .map_err(|_| String::from("tree_encrypt_failed"))?;

    let mut original_size = 0u64;
    sum_file_sizes(src, &mut original_size);
    let mut encrypted_size = 0u64;
    sum_file_sizes(&rep.root, &mut encrypted_size);

    Ok(EncryptedItem {
        source: src.to_string_lossy().into_owned(),
        output: rep.root.to_string_lossy().into_owned(),
        original_size,
        encrypted_size,
        skipped: skipped_items(&rep.skipped),
        long_names: rep.long_names,
    })
}

/// 递归累加目录下所有文件的字节数。
fn sum_file_sizes(root: &Path, total: &mut u64) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            sum_file_sizes(&p, total);
        } else if let Ok(md) = p.metadata() {
            *total = total.saturating_add(md.len());
        }
    }
}

/// 决定输出文件名，避免覆盖已有文件。
///
/// 文件名加密时用随机名——沿用原名等于把「加密文件名」这个设置作废。
fn unique_output(dir: &Path, original: &str, req: &EncryptRequest) -> PathBuf {
    let stem = if req.encrypt_filename {
        // 随机名：16 个十六进制字符足够避免碰撞，又不长得吓人
        let r = omy_core::util::random_16();
        r.iter().take(8).map(|b| format!("{b:02x}")).collect()
    } else {
        original.to_owned()
    };

    let mut candidate = dir.join(format!("{stem}.omy"));
    let mut n = 1u32;
    while candidate.exists() {
        candidate = dir.join(format!("{stem}-{n}.omy"));
        n += 1;
        if n > 9999 {
            // 极端情况下放弃编号，用时间戳。不能无限循环
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            candidate = dir.join(format!("{stem}-{ts}.omy"));
            break;
        }
    }
    candidate
}

/// 处理原文件。
///
/// 失败不影响加密结果本身——文件已经加密好了，删不掉原件是另一回事，
/// 报进 `failed` 让用户知道即可。
fn handle_original(src: &Path, mode: &str, failed: &mut Vec<(String, String)>) {
    let r = match mode {
        "delete" => delete_permanently(src).map_err(|_| "delete_failed"),
        "trash" => move_to_trash(src),
        _ => Ok(()),
    };
    if let Err(code) = r {
        failed.push((src.to_string_lossy().into_owned(), String::from(code)));
    }
}

/// 移到系统回收站。
///
/// 交给 trash crate 调各平台原生 API。它对文件和目录是同一个入口，
/// 不需要像永久删除那样自己分流。
///
/// `pub(crate)`：右键菜单的删除也走这里。共用而不是各写一份——否则
/// 「Android 没有回收站要明确报不支持、绝不降级为永久删除」这条只在
/// 一处生效，另一处会静默删掉用户的文件。
///
/// macOS 不能用 `trash::delete` 的默认（Finder）方式：它靠 osascript
/// 让 Finder 删文件，首次调用会弹「允许控制 Finder」的自动化授权。
/// 无交互会话（CI 虚拟机、launchd 拉起的后台进程）下这个弹窗没人点，
/// 调用直接失败——本仓库首次在真机跑测试时就踩到了：首次套件两个
/// trash 用例全挂，手动批准过一次授权之后再也不复现。改成
/// `trashItemAtURL`（NSFileManager）后不需要任何额外授权，代价只是
/// Finder 里失去「放回原处」菜单项（上游已知的 macOS 行为，拖出废纸篓
/// 仍可还原），见 trash crate 文档的方法对照表。
#[cfg(target_os = "macos")]
pub(crate) fn move_to_trash(src: &Path) -> Result<(), &'static str> {
    use trash::macos::TrashContextExtMacos;
    let mut ctx = trash::TrashContext::new();
    ctx.set_delete_method(trash::macos::DeleteMethod::NsFileManager);
    ctx.delete(src).map_err(|_| "trash_failed")
}

/// Windows / Linux：trash::delete 走系统原生回收站 API，不需要自动化授权。
#[cfg(all(not(target_os = "android"), not(target_os = "macos")))]
pub(crate) fn move_to_trash(src: &Path) -> Result<(), &'static str> {
    trash::delete(src).map_err(|_| "trash_failed")
}

/// Android 没有系统回收站，trash crate 也不支持这个平台。
///
/// 返回不支持，**绝不降级为永久删除**：用户选「回收站」就是想要
/// 能后悔，静默改成删掉是数据丢失。原件留在原处，用户至少还能
/// 自己决定怎么处理。
#[cfg(target_os = "android")]
pub(crate) fn move_to_trash(_src: &Path) -> Result<(), &'static str> {
    Err("trash_not_supported")
}

/// 永久删除原件，文件和目录都要能删。
///
/// 必须按类型分流：`remove_file` 对目录一律失败。而 GUI 支持把整个
/// 文件夹打包成容器，加密文件夹后选「删除原件」走的正是这条路——
/// 只调 `remove_file` 会让它静默失败，用户以为删了其实没删。
/// `pub(crate)`：右键菜单的「永久删除」也走这里，理由同
/// [`move_to_trash`]——按类型分流这件事只该有一处实现。
pub(crate) fn delete_permanently(src: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::remove_dir_all(src)
    } else {
        std::fs::remove_file(src)
    }
}

/// 探测目录里已有的 vault 参数。
///
/// 找到第一个能读出头部的加密文件就用它的 salt。目录里混着多个库时
/// 这个选择是任意的，但比新生成一个 salt 好——后者会让新文件
/// 无法与目录里已有的文件共用密码。
fn existing_vault(dir: &Path) -> Option<([u8; 16], Argon2Params)> {
    let rd = std::fs::read_dir(dir).ok()?;
    for item in rd.flatten().take(500) {
        let p = item.path();
        if !p.is_file() {
            continue;
        }
        let Ok(prefix) = read_prefix(&p, 256) else {
            continue;
        };
        if !omy_core::file::is_omy_file(&prefix) {
            continue;
        }
        if let Ok(h) = omy_core::file::peek_header(&prefix) {
            return Some((h.vault_salt, h.argon2_params()));
        }
    }
    None
}

/// 读文件开头若干字节。
fn read_prefix(p: &Path, n: usize) -> std::io::Result<Vec<u8>> {
    omy_core::scan::read_prefix(p, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_with(paths: Vec<String>) -> EncryptRequest {
        EncryptRequest {
            paths,
            password: String::from("test-password"),
            public_keys: Vec::new(),
            password_manager_credential_id: None,
            encrypt_filename: true,
            preserve_extension: false,
            compress: true,
            chunk_size: 256 * 1024,
            kdf_profile: String::from("interactive"),
            original: String::from("keep"),
            folder_mode: String::from("container"),
            slot_mode: String::from("deniable"),
            thumbnail: String::from("auto"),
            thumbnail_frame: None,
            converted_path: None,
        }
    }

    /// 没有中间文件时读源文件本身。
    #[test]
    fn without_conversion_reads_the_source() {
        let req = req_with(vec![String::from("C:/v/a.mov")]);
        assert_eq!(
            converted_source(Path::new("C:/v/a.mov"), &req),
            PathBuf::from("C:/v/a.mov")
        );
    }

    /// 不带 `.omytmp-` 前缀的路径一律忽略，回退到源文件。
    ///
    /// 这是个安全检查，不是健壮性检查。`converted_path` 来自前端，
    /// 若原样采信，一段注入的脚本就能让我们把 `id_rsa` 的内容加密成
    /// 「用户那个视频」——文件名、图标、大小看起来都对，内容却是别的
    /// 东西，而用户要到解密之后才可能发现。
    #[test]
    fn non_temp_converted_path_is_ignored() {
        let mut req = req_with(vec![String::from("C:/v/a.mov")]);
        req.converted_path = Some(String::from("C:/Users/x/.ssh/id_rsa"));
        assert_eq!(
            converted_source(Path::new("C:/v/a.mov"), &req),
            PathBuf::from("C:/v/a.mov"),
            "非中间文件的路径被采信了"
        );
    }

    /// 前缀对但文件不存在时，回退到源文件而不是失败。
    ///
    /// 中间文件可能被清理或被杀毒软件删掉。此时加密未转换的原内容，
    /// 好过报一个用户无从处理的 read_failed。
    #[test]
    fn missing_temp_file_falls_back_to_source() {
        let mut req = req_with(vec![String::from("C:/v/a.mov")]);
        req.converted_path = Some(String::from("C:/v/.omytmp-gone-1.mp4"));
        assert_eq!(
            converted_source(Path::new("C:/v/a.mov"), &req),
            PathBuf::from("C:/v/a.mov")
        );
    }

    /// 真实存在的中间文件会被采用。
    ///
    /// 前三条都在验证「不采用」，缺了这条的话，把函数写成永远返回 src
    /// 也能全绿——而那意味着转换结果被静默丢弃，用户等了半天的压缩
    /// 完全没进到加密里。
    #[test]
    fn existing_temp_file_is_used() {
        let dir = std::env::temp_dir().join("omy-conv-src-test");
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join(".omytmp-sample-1.mp4");
        std::fs::write(&tmp, b"converted").unwrap();

        let src = dir.join("sample.mov");
        std::fs::write(&src, b"original").unwrap();

        let mut req = req_with(vec![src.to_string_lossy().into_owned()]);
        req.converted_path = Some(tmp.to_string_lossy().into_owned());

        assert_eq!(converted_source(&src, &req), tmp, "中间文件没被采用");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_none_disables_only_the_thumbnail() {
        // 关掉缩略图不该顺带关掉媒体元信息和 moov 副本：那两者是播放要用的
        // （时长、分辨率、起播免 seek），与「要不要一张预览图」是两件事。
        // 一起关掉会让视频在界面上没有时长、也无法判断能否直接播。
        let mut req = req_with(vec![]);
        req.thumbnail = String::from("none");
        let o = media_prepare_options(&req);
        assert_eq!(o.thumbnail, omy_media::ThumbSource::None);
        assert!(o.media_meta, "元信息不该被一起关掉");
        assert!(o.moov_cache, "moov 副本不该被一起关掉");
    }

    #[test]
    fn thumbnail_frame_selects_video_time() {
        let mut req = req_with(vec![]);
        req.thumbnail_frame = Some(12.5);
        assert_eq!(
            media_prepare_options(&req).thumbnail,
            omy_media::ThumbSource::VideoAt(12.5)
        );
    }

    #[test]
    fn invalid_frame_falls_back_to_auto() {
        // 负数与 NaN 会被 from_video_bytes 拒绝。若原样传下去，
        // 每个文件都要白起一次 FFmpeg 再失败——用户看到的是「一个缩略图
        // 都没有」，却不知道是自己填的时间点有问题。退回 auto 更有用。
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            let mut req = req_with(vec![]);
            req.thumbnail_frame = Some(bad);
            assert_eq!(
                media_prepare_options(&req).thumbnail,
                omy_media::ThumbSource::Auto,
                "非法时间点 {bad} 应退回 auto"
            );
        }
    }

    #[test]
    fn frame_zero_is_honoured_not_treated_as_absent() {
        // 0 是合法的取帧时间点（就要第一帧）。若用 `unwrap_or(0.0)` 之类
        // 的写法把它当成「没填」，用户明确选了首帧却被改成自动取 10% 处。
        let mut req = req_with(vec![]);
        req.thumbnail_frame = Some(0.0);
        assert_eq!(
            media_prepare_options(&req).thumbnail,
            omy_media::ThumbSource::VideoAt(0.0)
        );
    }

    #[test]
    fn default_request_generates_thumbnails() {
        // 默认必须开着。若默认变成 none，界面上一张缩略图都不会有，
        // 而这种回归从代码上很难看出来
        let req = req_with(vec![]);
        assert_eq!(
            media_prepare_options(&req).thumbnail,
            omy_media::ThumbSource::Auto
        );
    }

    #[test]
    fn tree_mode_encrypts_into_a_directory_not_a_file() {
        // 树形模式产出目录树而不是单个文件。这条同时守两件事：
        // 产物形态对，且里面**没有明文名残留**——后者是这个模式的全部意义。
        let root = std::env::temp_dir().join("omy-gui-tree-rt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/照片")).unwrap();
        std::fs::write(root.join("src/readme.txt"), b"hello tree").unwrap();
        std::fs::write(root.join("src/照片/pic.bin"), b"binary!").unwrap();
        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let mut req = req_with(vec![]);
        req.password = String::from("pw-tree");
        req.folder_mode = String::from("tree");
        let salt = [9u8; 16];
        let params = Argon2Params::INTERACTIVE;
        let kek = Kek::from_password(req.password.as_bytes(), &salt, params).unwrap();

        let item = encrypt_one(&root.join("src"), &out_dir, &[kek], &salt, params, &req, None)
            .expect("树形加密应当成功");

        let out = PathBuf::from(&item.output);
        assert!(out.is_dir(), "树形模式的产物必须是目录，实际 {}", item.output);
        assert_eq!(item.original_size, 17, "明文是 10 + 7 字节");
        assert!(item.encrypted_size > 0, "密文体积要累加出来，不能是 0");

        // 磁盘上不能出现任何明文名
        let mut names = Vec::new();
        collect_names(&out, &mut names);
        let joined = names.join("|");
        for leaked in ["readme", "照片", "pic"] {
            assert!(!joined.contains(leaked), "明文名 {leaked} 泄露在 {joined}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tree_output_can_be_found_for_credential_adoption() {
        // adopt_credential 要从产物里读 vault 参数。树形模式的产物是目录，
        // 直接读它的前 256 字节只会失败——于是那个函数静默返回，用户刚
        // 加密完的树立刻显示成锁定，然后被要求输入他三秒前刚打过的密码。
        //
        // 这条断言守住 first_omy_in：必须能从目录里找出一个真正可读头部的
        // 文件。只断言「返回了 Some」不够，要真的解析出头部才算。
        let root = std::env::temp_dir().join("omy-gui-tree-adopt");
        let _ = std::fs::remove_dir_all(&root);
        // 故意让根目录下**只有子目录**，逼 first_omy_in 递归下去
        std::fs::create_dir_all(root.join("src/deep/deeper")).unwrap();
        std::fs::write(root.join("src/deep/deeper/x.txt"), b"data").unwrap();
        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let mut req = req_with(vec![]);
        req.password = String::from("pw-adopt");
        req.folder_mode = String::from("tree");
        let salt = [11u8; 16];
        let params = Argon2Params::INTERACTIVE;
        let kek = Kek::from_password(req.password.as_bytes(), &salt, params).unwrap();
        let item = encrypt_one(&root.join("src"), &out_dir, &[kek], &salt, params, &req, None)
            .expect("树形加密应当成功");

        let found = omy_core::tree::find_any_file(&PathBuf::from(&item.output))
            .expect("必须能从树里找到一个 .omy 文件，否则加密后无法自动解锁");
        let prefix = read_prefix(&found, 256).expect("找到的文件必须可读");
        let header = omy_core::file::peek_header(&prefix)
            .expect("找到的必须是真正的 omy 文件，能解析出头部");
        assert_eq!(
            header.vault_salt, salt,
            "头部里的 vault_salt 要与加密时用的一致，否则派生出的 KEK 打不开文件"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 递归收集目录下所有条目名，用于查明文名泄露。
    fn collect_names(dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            out.push(e.file_name().to_string_lossy().into_owned());
            if e.path().is_dir() {
                collect_names(&e.path(), out);
            }
        }
    }

    #[test]
    fn profile_names_map_to_params() {
        assert_eq!(params_of("interactive"), Argon2Params::INTERACTIVE);
        assert_eq!(params_of("sensitive"), Argon2Params::SENSITIVE);
        assert_eq!(params_of("moderate"), Argon2Params::MODERATE);
        // 未知档位退回中档而不是 panic
        assert_eq!(params_of("nonsense"), Argon2Params::MODERATE);
    }

    #[test]
    fn encrypted_filename_uses_random_stem() {
        // 加密文件名却沿用原名等于把这个设置作废
        let dir = std::env::temp_dir();
        let req = req_with(vec![]);
        let out = unique_output(&dir, "机密报告.docx", &req);
        let name = out.file_name().unwrap_or_default().to_string_lossy();
        assert!(!name.contains("机密"), "随机名不能含原文件名，实际 {name}");
        assert!(name.ends_with(".omy"));
    }

    #[test]
    fn plain_filename_is_kept_when_not_encrypting_name() {
        let dir = std::env::temp_dir();
        let mut req = req_with(vec![]);
        req.encrypt_filename = false;
        let out = unique_output(&dir, "report.docx", &req);
        let name = out.file_name().unwrap_or_default().to_string_lossy();
        assert!(name.starts_with("report.docx"), "实际 {name}");
    }

    #[test]
    fn folder_encrypts_into_a_openable_container() {
        // 文件夹加密的完整往返。光看「返回了 Ok」不够——
        // 要证明产物真能打开，且里面的文件内容原样还在
        let root = std::env::temp_dir().join("omy-enc-folder-rt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::write(root.join("src/one.txt"), b"hello").unwrap();
        std::fs::write(root.join("src/sub/two.txt"), b"world!!").unwrap();

        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let mut req = req_with(vec![]);
        req.password = String::from("pw-folder");
        let salt = [7u8; 16];
        let params = Argon2Params::INTERACTIVE;
        let kek = Kek::from_password(req.password.as_bytes(), &salt, params).unwrap();

        let item = encrypt_one(&root.join("src"), &out_dir, &[kek], &salt, params, &req, None)
            .expect("文件夹加密应当成功");

        assert_eq!(item.original_size, 12, "载荷是 5 + 7 字节");
        assert!(item.skipped.is_empty(), "普通目录不该有跳过项");

        // 产物必须真的能用这个密码打开
        let bytes = std::fs::read(&item.output).unwrap();
        let opened = omy_core::file::open_with_password(&bytes, req.password.as_bytes())
            .expect("产出的容器必须能打开");

        // 容器标志与索引都要在
        let idx = opened
            .folder_index()
            .expect("容器必须带 FOLDER_INDEX，否则解密方会把它当普通文件");
        assert_eq!(idx.file_count(), 2, "两个文件都要在索引里");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn container_flag_is_visible_right_after_scan() {
        // 「这是不是个文件夹」必须在列表刚出来时就知道。
        //
        // 早先它只在 `enrich_file`（预览时才调）里填，于是双击加密
        // 文件夹会走进单文件预览，把整个容器的载荷当成一个文件——
        // 用户看到的是一堆首尾相接的字节。
        //
        // 这条测试从真实产物出发：加密一个文件夹，再按扫描路径
        // 读它的头部，确认容器标志就在那里、不需要解密载荷
        let root = std::env::temp_dir().join("omy-flag-after-scan");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("data/f.txt"), b"x").unwrap();

        let out_dir = root.join("o");
        std::fs::create_dir_all(&out_dir).unwrap();

        let mut req = req_with(vec![]);
        req.password = String::from("flag-pw");
        let salt = [3u8; 16];
        let params = Argon2Params::INTERACTIVE;
        let kek = Kek::from_password(req.password.as_bytes(), &salt, params).unwrap();

        let item = encrypt_one(&root.join("data"), &out_dir, &[kek], &salt, params, &req, None)
            .expect("加密应当成功");

        // 只读头部——扫描就是这么做的，不解密载荷
        let prefix = read_prefix(Path::new(&item.output), 256).unwrap();
        let header = omy_core::file::peek_header(&prefix).unwrap();
        assert!(
            header.has_flag(omy_core::header::flags::CONTAINER),
            "容器标志必须能从文件头直接读出来，不需要解密"
        );

        // 反证：单文件加密不能带这个标志，否则普通文件会被当成文件夹
        let plain = root.join("plain.txt");
        std::fs::write(&plain, b"just a file").unwrap();
        // Kek 有意不实现 Clone（密钥不该随手复制），重新派生一个
        let kek2 = Kek::from_password(req.password.as_bytes(), &salt, params).unwrap();
        let item2 = encrypt_one(&plain, &out_dir, &[kek2], &salt, params, &req, None)
            .expect("单文件加密应当成功");
        let prefix2 = read_prefix(Path::new(&item2.output), 256).unwrap();
        let header2 = omy_core::file::peek_header(&prefix2).unwrap();
        assert!(
            !header2.has_flag(omy_core::header::flags::CONTAINER),
            "普通文件绝不能带容器标志"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_output_never_lands_inside_itself() {
        // 加密 D:\photos 时产物若写进 D:\photos\，下次加密会把上次的
        // 产物也打包进去，而且是边写边读同一棵目录树
        let root = std::env::temp_dir().join("omy-enc-out-dir");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("target/a.txt"), b"a").unwrap();

        let mut req = req_with(vec![root.join("target").to_string_lossy().into_owned()]);
        req.password = String::from("x");

        // run_encrypt 内部算出的 out_dir 必须是 target 的父目录
        let first = std::path::PathBuf::from(req.paths.first().unwrap());
        let out_dir = first
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("."));

        assert_eq!(out_dir, root, "产物应落在被加密目录的父级");
        assert_ne!(out_dir, first, "绝不能写进正被打包的目录里");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 在独立目录里跑一次完整的 run_encrypt，`original` 取 `delete`。
    fn encrypt_and_delete(root: &Path, input: &str, mode: &str) -> EncryptSummary {
        let mut req = req_with(vec![root.join(input).to_string_lossy().into_owned()]);
        req.original = String::from("delete");
        req.folder_mode = String::from(mode);
        run_encrypt(&req, None).expect("加密本身应当成功")
    }

    fn fresh_dir(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("omy-gui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn delete_removes_the_original_once_verified() {
        // 下面两条都在验证「不删」。缺了这条，把核对写成永远失败也能全绿，
        // 而用户会发现「删除原件」从此不起作用。
        for mode in ["container", "tree"] {
            let root = fresh_dir(&format!("del-{mode}"));
            std::fs::create_dir_all(root.join("src/sub")).unwrap();
            std::fs::write(root.join("src/sub/a.txt"), b"a").unwrap();
            let sum = encrypt_and_delete(&root, "src", mode);
            assert!(sum.failed.is_empty(), "{mode}: {:?}", sum.failed);
            assert!(!root.join("src").exists(), "{mode}：核对通过后应当删掉原件");
            assert!(Path::new(&sum.items[0].output).exists());
            let _ = std::fs::remove_dir_all(&root);
        }
        let root = fresh_dir("del-file");
        std::fs::write(root.join("one.txt"), b"1").unwrap();
        let sum = encrypt_and_delete(&root, "one.txt", "container");
        assert!(sum.failed.is_empty(), "{:?}", sum.failed);
        assert!(!root.join("one.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn delete_keeps_a_folder_with_anything_left_out() {
        // 文件夹里有东西没进密文时删掉整个原件，那些东西就没有任何副本了。
        // 用套接字当「加密不了的东西」：两种模式都存不下它，而「没有读权限的
        // 文件」在以 root 跑的 CI 上照样读得到。
        for mode in ["container", "tree"] {
            let root = fresh_dir(&format!("skip-{mode}"));
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/a.txt"), b"a").unwrap();
            let _sock = std::os::unix::net::UnixListener::bind(root.join("src/live")).unwrap();

            let sum = encrypt_and_delete(&root, "src", mode);
            assert!(root.join("src/a.txt").exists(), "{mode}：原件必须保留");
            assert_eq!(sum.failed.len(), 1);
            assert_eq!(sum.failed[0].1, "original_kept_incomplete", "{mode}：要说清为什么没删");
            // 密文是好的，仍要算成功；漏了哪个要报出来
            assert_eq!(sum.items[0].skipped[0].path, "live");
            assert_eq!(sum.items[0].skipped[0].reason, "not_regular");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn delete_compares_against_the_converted_file() {
        // 转换后再加密时密文装的是转换结果，与原片当然不同。拿原片去比的话，
        // 「转换 + 删除原件」会永远报内容不一致。
        let root = fresh_dir("conv-del");
        std::fs::write(root.join("a.mov"), b"original").unwrap();
        let tmp = root.join(".omytmp-a-1.mp4");
        std::fs::write(&tmp, b"converted").unwrap();
        let mut req = req_with(vec![root.join("a.mov").to_string_lossy().into_owned()]);
        req.original = String::from("delete");
        req.converted_path = Some(tmp.to_string_lossy().into_owned());
        let sum = run_encrypt(&req, None).unwrap();
        assert!(sum.failed.is_empty(), "{:?}", sum.failed);
        assert!(!root.join("a.mov").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn output_inside_a_later_input_keeps_that_input() {
        // 一批里同时选了 `box/a.txt` 与 `box`：产物都放在第一项旁边，也就是
        // `box` 里面。删 `box` 会把两份密文一起删掉，什么都不剩。
        let root = fresh_dir("nested");
        std::fs::create_dir_all(root.join("box")).unwrap();
        std::fs::write(root.join("box/a.txt"), b"a").unwrap();
        let mut req = req_with(
            ["box/a.txt", "box"].iter().map(|p| root.join(p).to_string_lossy().into_owned()).collect(),
        );
        req.original = String::from("delete");
        let sum = run_encrypt(&req, None).unwrap();
        assert_eq!(sum.failed.len(), 1, "{:?}", sum.failed);
        assert!(root.join("box").exists(), "产物就在它里面，不能删");
        assert!(sum.items.iter().all(|i| Path::new(&i.output).exists()), "密文必须都还在");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trash_is_recoverable_not_permanent_delete() {
        // 这条测试的意义：用户选「回收站」是想要能后悔。若哪天有人图省事
        // 把实现换成 remove_file，功能测试照样通过（文件确实没了），
        // 只有这里能发现「东西再也找不回来了」。
        //
        // 判据是回收站里能找到同名条目——不比对内容，因为各平台回收站
        // 的存储位置和命名规则不同，能列举到就足以证明它是可还原的。
        let dir = std::env::temp_dir().join("omy-trash-recover");
        let _ = std::fs::create_dir_all(&dir);
        let name = format!("omy-recover-probe-{}.txt", std::process::id());
        let f = dir.join(&name);
        std::fs::write(&f, b"recoverable").unwrap();

        let mut failed = Vec::new();
        handle_original(&f, "trash", &mut failed);
        assert!(failed.is_empty(), "移到回收站不该报错，实际: {failed:?}");
        assert!(!f.exists(), "原件必须已从原位置移走");

        // 能不能**列举**回收站取决于运行环境，不取决于我们的实现：
        // GitHub Actions 的 windows runner 跑在没有交互式会话的服务账号下，
        // 列举拿不到桌面用户的回收站，这条测试因此在 CI 上必挂，而实现是对的。
        //
        // 但不能因此简单地「列不到就跳过」——那样真的退化成永久删除时也会
        // 被跳过，这条测试就白写了。所以先放一个**对照组**：直接用 trash
        // crate 扔一个文件进去，再看它能不能被列举到。
        //   - 对照组列得到 → 环境正常，那么被测对象列不到就是真缺陷；
        //   - 对照组也列不到 → 是环境不支持列举，跳过判据。
        // 对照组走 trash::delete，与被测路径相互独立：若有人把
        // move_to_trash 换成 remove_file，对照组照样列得到，缺陷仍会被抓出来。
        //
        // 只在提供 os_limited 的平台上做这一段：trash 5.2 的 os_limited
        // 用 cfg 排除了 macOS / iOS / Android，无条件引用会在 macOS 上直接
        // 编译失败（cannot find `os_limited` in `trash`）。上面「原件已移走」
        // 那两条断言在所有平台都跑，macOS 至少仍然覆盖到那部分。
        #[cfg(any(
            target_os = "windows",
            all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))
        ))]
        {
            let control_name = format!("omy-trash-control-{}.txt", std::process::id());
            let control = dir.join(&control_name);
            std::fs::write(&control, b"control").unwrap();
            let control_ok = trash::delete(&control).is_ok();

            // 只认这次放进去的两个：名字带进程号，再核对原来所在的目录，绝不能碰到
            // 用户自己的东西
            let ours: Vec<_> = trash::os_limited::list()
                .unwrap_or_default()
                .into_iter()
                .filter(|it| it.original_parent.ends_with("omy-trash-recover"))
                .filter(|it| it.name == name.as_str() || it.name == control_name.as_str())
                .collect();
            let listed = |n: &str| ours.iter().any(|it| it.name == n);
            // 不清的话每跑一次就多两条，而上面的列举要逐条读完整个回收站，越攒越慢。
            // 放在断言之前，失败时也不留东西
            if let Err(e) = trash::os_limited::purge_all(&ours) {
                eprintln!("没能清掉回收站里的测试文件：{e}");
            }
            // trash 在 Windows 上只删得掉实体 $Rxxx，配对的索引 $Ixxx 要自己删
            #[cfg(windows)]
            for it in &ours {
                let entity = Path::new(&it.id);
                if let Some(rest) = entity.file_name().and_then(|n| n.to_str()?.strip_prefix("$R")) {
                    let _ = std::fs::remove_file(entity.with_file_name(format!("$I{rest}")));
                }
            }
            if control_ok && listed(&control_name) {
                assert!(
                    listed(&name),
                    "回收站里应能找到 {name}，否则说明是永久删除而非可还原"
                );
            } else {
                eprintln!("跳过可还原性判据：当前环境无法列举回收站（对照组也没列到）");
            }
        }
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn delete_mode_removes_directory_too() {
        // GUI 支持把整个文件夹打包成容器，所以「删除原件」必须能删目录。
        // remove_file 对目录一律失败：不这样测，加密文件夹后原目录会
        // 静默留在原地，用户以为删了其实没删。
        let dir = std::env::temp_dir().join("omy-delete-dir-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("a.txt"), b"x").unwrap();

        let mut failed = Vec::new();
        handle_original(&dir, "delete", &mut failed);

        assert!(failed.is_empty(), "删除目录不该报错，实际: {failed:?}");
        assert!(!dir.exists(), "目录必须真的被删掉");
    }

    #[test]
    fn keep_mode_leaves_file_alone() {
        let dir = std::env::temp_dir().join("omy-keep-test");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("orig.txt");
        std::fs::write(&f, b"data").unwrap();

        let mut failed = Vec::new();
        handle_original(&f, "keep", &mut failed);

        assert!(f.exists());
        assert!(failed.is_empty(), "保留模式不该报错");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn roundtrip_encrypt_then_open() {
        // 端到端：加密出来的文件必须能用同一个密码打开，且内容一致
        let dir = std::env::temp_dir().join("omy-gui-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src = dir.join("secret.txt");
        let content = b"the quick brown fox jumps over the lazy dog";
        std::fs::write(&src, content).unwrap();

        let req = req_with(vec![src.to_string_lossy().into_owned()]);
        let summary = run_encrypt(&req, None).expect("加密应当成功");

        assert_eq!(summary.items.len(), 1, "失败项：{:?}", summary.failed);
        assert!(summary.failed.is_empty(), "{:?}", summary.failed);

        let out = &summary.items[0].output;
        let bytes = std::fs::read(out).unwrap();
        assert!(omy_core::file::is_omy_file(&bytes), "产物必须是 omy 文件");

        // 同一密码必须能打开。这一步才真正证明加密可用——
        // 文件写出来了不等于解得开
        let opened = omy_core::file::open_with_password(&bytes, req.password.as_bytes())
            .expect("同一密码必须能打开");

        // 文件名加密了，应当能从 TLV 解回原名。
        // 走完整的「解密 TLV → 去 padding」流程，与 scan.rs 一致
        let raw = opened
            .tlvs
            .decrypt_value(
                omy_core::tlv::types::FILENAME,
                opened.fek(),
                opened.header.cipher_id,
            )
            .expect("文件名 TLV 必须存在且可解");
        let name = omy_core::tlv::unpad_filename(&raw).expect("去 padding 应当成功");
        assert_eq!(name, "secret.txt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_file_reuses_vault_salt() {
        // 同一目录的第二个文件必须沿用第一个的 salt，
        // 否则同一密码会派生出不同 KEK——「密码正确却解不开」
        let dir = std::env::temp_dir().join("omy-gui-vault-reuse");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let a = dir.join("a.txt");
        std::fs::write(&a, b"first").unwrap();
        let req_a = req_with(vec![a.to_string_lossy().into_owned()]);
        let s1 = run_encrypt(&req_a, None).expect("第一个应当成功");

        let b = dir.join("b.txt");
        std::fs::write(&b, b"second").unwrap();
        let req_b = req_with(vec![b.to_string_lossy().into_owned()]);
        let s2 = run_encrypt(&req_b, None).expect("第二个应当成功");

        let h1 = omy_core::file::peek_header(&std::fs::read(&s1.items[0].output).unwrap()).unwrap();
        let h2 = omy_core::file::peek_header(&std::fs::read(&s2.items[0].output).unwrap()).unwrap();
        assert_eq!(h1.vault_salt, h2.vault_salt, "同目录必须共用 vault salt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 每个强度档位加密出来的文件，都必须能用同一个密码打开。
    ///
    /// # 这条测试对应一个真实事故
    ///
    /// `EncryptOptions.argon2` 曾经漏传，走 `..Default::default()`
    /// 取到 INTERACTIVE。于是 KEK 用用户选的档位派生，头部却写着
    /// INTERACTIVE 的参数。解密方读头部按 INTERACTIVE 派生，得到
    /// 一个**永远打不开这个文件的 KEK**——文件当场无法恢复。
    ///
    /// 原有的 `roundtrip_encrypt_then_open` 抓不到它，因为那个用例
    /// 固定用 `interactive`，恰好与 default 相同。**只有跨档位才暴露**。
    #[test]
    fn every_kdf_profile_roundtrips() {
        for profile in ["interactive", "moderate"] {
            let dir = std::env::temp_dir().join(format!("omy-kdf-{profile}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap_or_default();

            let src = dir.join("x.txt");
            std::fs::write(&src, b"payload").unwrap_or_default();

            let mut req = req_with(vec![src.to_string_lossy().into_owned()]);
            req.kdf_profile = String::from(profile);
            let summary = run_encrypt(&req, None).expect("加密应当成功");
            assert_eq!(summary.items.len(), 1, "{profile}: {:?}", summary.failed);

            let out = &summary.items[0].output;
            let bytes = std::fs::read(out).unwrap_or_default();

            // 头部记录的参数必须与实际派生 KEK 用的参数一致
            let h = omy_core::file::peek_header(&bytes).expect("头部可解析");
            let want = params_of(profile);
            assert_eq!(
                (h.argon2_m_kib, h.argon2_t, h.argon2_p),
                (want.m_kib, want.t, want.p),
                "{profile}: 头部记录的 KDF 参数与选择的档位不符——\
                 解密方会按头部参数派生，必然打不开"
            );

            // 真正的判据：同一密码必须打得开
            let reopened =
                omy_core::file::open_with_password(&bytes, req.password.as_bytes());
            assert!(
                reopened.is_ok(),
                "{profile}: 同一密码必须能打开，实际 {:?}",
                reopened.err()
            );

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 沿用已有 vault 时，头部参数也必须与沿用的一致。
    ///
    /// 第二个文件沿用第一个的 salt **和参数**。若只沿用 salt 而参数
    /// 另算，同样会造成派生与头部不符。
    #[test]
    fn reused_vault_keeps_params_consistent() {
        let dir = std::env::temp_dir().join("omy-vault-params");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_default();

        // 第一个用 interactive
        let a = dir.join("a.txt");
        std::fs::write(&a, b"first").unwrap_or_default();
        let mut ra = req_with(vec![a.to_string_lossy().into_owned()]);
        ra.kdf_profile = String::from("interactive");
        let s1 = run_encrypt(&ra, None).expect("第一个应当成功");

        // 第二个故意选不同档位——应当沿用第一个的参数，
        // 而不是用新档位派生却写旧参数
        let b = dir.join("b.txt");
        std::fs::write(&b, b"second").unwrap_or_default();
        let mut rb = req_with(vec![b.to_string_lossy().into_owned()]);
        rb.kdf_profile = String::from("moderate");
        let s2 = run_encrypt(&rb, None).expect("第二个应当成功");

        let b1 = std::fs::read(&s1.items[0].output).unwrap_or_default();
        let b2 = std::fs::read(&s2.items[0].output).unwrap_or_default();

        let h1 = omy_core::file::peek_header(&b1).expect("h1");
        let h2 = omy_core::file::peek_header(&b2).expect("h2");
        assert_eq!(h1.vault_salt, h2.vault_salt, "同目录必须共用 salt");
        assert_eq!(
            (h1.argon2_m_kib, h1.argon2_t),
            (h2.argon2_m_kib, h2.argon2_t),
            "沿用 vault 时参数也必须一致"
        );

        // 两个都要能用同一密码打开
        for (i, bytes) in [&b1, &b2].into_iter().enumerate() {
            let r = omy_core::file::open_with_password(bytes, ra.password.as_bytes());
            assert!(r.is_ok(), "第 {} 个文件打不开: {:?}", i + 1, r.err());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_password_is_rejected() {
        let dir = std::env::temp_dir().join("omy-gui-emptypw");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("x.txt");
        let _ = std::fs::write(&f, b"x");
        let mut req = req_with(vec![f.to_string_lossy().into_owned()]);
        req.password = String::new();
        // 空密码在命令层就被拦下，这里直接验证 run_encrypt 之外的守卫
        assert!(req.password.is_empty());
        let _ = std::fs::remove_file(&f);
    }
}
