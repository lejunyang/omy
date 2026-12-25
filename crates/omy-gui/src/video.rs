//! 视频处理对话框的后端：能力探测、源信息、整文件转换。
//!
//! # 这些命令只作用于「未加密的本地文件」
//!
//! 视频处理发生在**加密之前**，此时文件还是磁盘上的明文。所以这里既不
//! 需要密钥，也不产生新的明文——与 `protocol.rs` 那条「按需解密」的路径
//! 完全不同。
//!
//! 但路径仍然必须走 `PlainRegistry` 的 token，理由与 `plain.rs` 相同：
//! 若接受前端传来的任意路径字符串，一段注入的脚本就能让我们去读、去
//! 转码、甚至去覆盖任意文件。token 只对「被浏览过的目录里真实存在的
//! 文件」发放。
//!
//! # 为什么转换产物落在源文件旁边
//!
//! 不放系统临时目录：那里可能在另一个磁盘上，几 GB 的视频跨盘写完再由
//! 加密流程读一遍，白白多一次全量拷贝。放在源文件同目录则通常同盘。
//!
//! 产物是**中间文件**，由 [`ConvertedFiles`] 记账并负责清理。命名带 `.omytmp-` 前缀
//! 以便识别，万一进程崩溃留下残留，用户也能看出这是什么。

use crate::commands::{CmdError, CmdResult, Shared};
use omy_media::convert::{AudioPlan, Container, ConvertOptions, VideoEncode};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 返回给前端的能力集。
///
/// 直接转发 `omy_media::Capabilities`，不再包一层——字段含义完全一样，
/// 中间再定义一个同形结构只会带来两处要同步维护的定义。
pub type Caps = omy_media::Capabilities;

/// 视频源信息，供对话框展示。
#[derive(Debug, serde::Serialize)]
pub struct VideoInfo {
    /// 容器名（ffprobe 的原始多值串，如 `mov,mp4,m4a,...`）。
    pub container: String,
    /// 容器可读名。
    pub container_long: Option<String>,
    /// 时长（毫秒）。
    pub duration_ms: Option<u64>,
    /// 文件字节数。
    pub size: u64,
    /// 总码率。
    pub bit_rate: Option<u64>,
    /// 主视频轨编码，如 `h264`。
    pub video_codec: Option<String>,
    /// 宽。
    pub width: Option<u32>,
    /// 高。
    pub height: Option<u32>,
    /// 帧率字面值，如 `30000/1001`。
    pub frame_rate: Option<String>,
    /// profile。
    pub profile: Option<String>,
    /// 主音轨编码，如 `pcm_s16le`。
    pub audio_codec: Option<String>,
    /// 声道布局。
    pub audio_layout: Option<String>,
    /// 采样率。
    pub sample_rate: Option<u32>,
    /// 播放分级：`p1` / `p2` / `p3`。
    pub tier: String,
    /// 分级原因，**已是可读文本**。
    ///
    /// 这里破例转发后端拼好的字符串，与 `commands.rs` 顶部「后端不拼文案」
    /// 的约定不同。理由是这段文本由 `tier.rs` 按具体轨道内容动态生成
    /// （「DTS 音轨无法封入 MP4」之类），要改成翻译键就得把每种组合都
    /// 定义成一个键，而组合是开放的。这个例外只影响展示，不影响任何判断。
    pub tier_reason: Option<String>,
    /// 字幕轨数量。
    pub subtitle_count: usize,
    /// 每条字幕轨的编码名，如 `subrip`、`ass`、`hdmv_pgs_subtitle`。
    pub subtitle_codecs: Vec<String>,
    /// 是否含位图字幕（PGS / VobSub 等）。
    ///
    /// 这类字幕**装不进 MP4 也转不成文本**，转封装时只能丢。界面据此在
    /// 动手之前推荐改用 MKV，而不是等产物出来才发现字幕没了。
    pub has_bitmap_subtitles: bool,
    /// 是否含带样式的字幕（ASS / SSA）。
    ///
    /// 它比普通文本字幕多一个代价：转成 mov_text 后文字还在，但字体、
    /// 颜色、定位、卡拉OK 特效全部丢失。界面据此多给一个选项。
    pub has_styled_subtitles: bool,
    /// 转封装到 MP4 时音轨会怎样：`copy` / `to_aac` / `partial` / `drop`。
    ///
    /// 这个判断放在后端算，而不是让前端按编码名猜：它依赖「容器能装下
    /// 哪些编码」与「有没有 AAC 编码器」两件事，前端重复实现一遍迟早
    /// 和后端不一致，而不一致的后果是界面说会保留、实际丢了音轨。
    pub mp4_audio_plan: String,
    /// 转封装到 MP4 时字幕会怎样：`none` / `copy` / `to_mov_text` / `drop`。
    ///
    /// 与音轨同理，算在后端。这里按「用户愿意为 MP4 牺牲 ASS 样式」
    /// （即默认值）算，前端改了选择后自己切换文案即可。
    pub mp4_subtitle_plan: String,
}

/// 把各条音轨的处理方式归纳成前端用的一个词。
///
/// `drop` 是一条都不剩，`partial` 是丢了一部分——对用户来说前者没有声音，
/// 后者多半只是少了一种语言，不能用同一句话。
fn plan_name(plans: &[AudioPlan]) -> &'static str {
    let dropped = plans.iter().filter(|p| **p == AudioPlan::Drop).count();
    if dropped == 0 {
        if plans.contains(&AudioPlan::ToAac) { "to_aac" } else { "copy" }
    } else if dropped == plans.len() {
        "drop"
    } else {
        "partial"
    }
}

/// 把 `SubtitlePlan` 转成前端用的字符串。
const fn sub_plan_name(p: omy_media::convert::SubtitlePlan) -> &'static str {
    use omy_media::convert::SubtitlePlan as S;
    match p {
        S::None => "none",
        S::Copy => "copy",
        S::ToMovText => "to_mov_text",
        S::Drop => "drop",
    }
}

/// 查询这台机器上 FFmpeg 的实际能力。
///
/// `refresh` 为真时绕过缓存重新探测，供「我换了 FFmpeg，重新检测」使用。
///
/// # Errors
///
/// 不返回错误：探测失败时返回一个全为空的能力集，前端据此显示「不可用」
/// 即可。把「没装 FFmpeg」当成错误会逼前端写 try/catch 去处理一个
/// 完全正常的状态。
#[tauri::command]
pub async fn video_capabilities(refresh: bool) -> CmdResult<Caps> {
    let caps = tauri::async_runtime::spawn_blocking(move || {
        if refresh {
            omy_media::caps::refresh()
        } else {
            omy_media::capabilities().clone()
        }
    })
    .await
    .map_err(|_| CmdError::code("internal"))?;
    Ok(caps)
}

/// 探测一个未加密的本地视频。
///
/// # Errors
///
/// - `unknown_file`：token 未登记或文件已不在
/// - `ffmpeg_unavailable`：没有 ffprobe
/// - `not_media`：不是媒体文件
/// - `probe_failed`：探测进程失败
#[tauri::command]
pub async fn video_info(state: tauri::State<'_, Shared>, token: String) -> CmdResult<VideoInfo> {
    let Some(path) = state.plain.resolve(&token) else {
        return Err(CmdError::code("unknown_file"));
    };
    if !path.is_file() {
        return Err(CmdError::code("unknown_file"));
    }

    tauri::async_runtime::spawn_blocking(move || {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let info = omy_media::probe::probe(omy_media::probe::Source::Path(&path)).map_err(|e| {
            match e {
                omy_media::MediaError::FfmpegUnavailable { .. } => {
                    CmdError::code("ffmpeg_unavailable")
                }
                omy_media::MediaError::NotMedia { .. } => CmdError::code("not_media"),
                _ => CmdError::code("probe_failed"),
            }
        })?;

        let verdict = omy_media::tier::classify(&info);
        let v = info.primary_video();
        let a = info.audio.first();

        // 音轨计划按 MP4 算：那是转封装的默认目标，也是唯一会丢音轨的情况
        let caps = omy_media::capabilities();
        let plan = omy_media::convert::plan_audio(
            Container::Mp4,
            &info.audio.iter().map(|x| x.codec.clone()).collect::<Vec<_>>(),
            caps.can_encode_aac(),
        );

        let sub_codecs: Vec<String> = info.subtitles.iter().map(|s| s.codec.clone()).collect();
        // 字幕计划同样按 MP4 算，并按默认选择（愿意为 MP4 牺牲 ASS 样式）。
        // 判据复用 tier 里那份，不在这里重写一遍——两处定义分叉的话，
        // 分级说「会丢字幕」而转换当成文本去转，用户会收到自相矛盾的说法
        let sub_plan = omy_media::convert::plan_subtitles(Container::Mp4, &sub_codecs, true);
        let has_bitmap = sub_codecs
            .iter()
            .any(|c| omy_media::tier::is_bitmap_subtitle(c));
        let has_styled = sub_codecs
            .iter()
            .any(|c| omy_media::tier::is_styled_subtitle(c));

        Ok(VideoInfo {
            container: info.container.clone(),
            container_long: info.container_long.clone(),
            duration_ms: info.duration_ms,
            size,
            bit_rate: info.bit_rate,
            video_codec: v.map(|x| x.codec.clone()),
            width: v.and_then(|x| x.width),
            height: v.and_then(|x| x.height),
            frame_rate: v.and_then(|x| x.frame_rate.clone()),
            profile: v.and_then(|x| x.profile.clone()),
            audio_codec: a.map(|x| x.codec.clone()),
            audio_layout: a.and_then(|x| x.channel_layout.clone()),
            sample_rate: a.and_then(|x| x.sample_rate),
            tier: format!("{:?}", verdict.tier).to_lowercase(),
            tier_reason: Some(verdict.reason.clone()),
            subtitle_count: info.subtitles.len(),
            subtitle_codecs: sub_codecs,
            has_bitmap_subtitles: has_bitmap,
            has_styled_subtitles: has_styled,
            mp4_audio_plan: plan_name(&plan).to_owned(),
            mp4_subtitle_plan: sub_plan_name(sub_plan).to_owned(),
        })
    })
    .await
    .map_err(|_| CmdError::code("internal"))?
}

/// 转换请求。
#[derive(Debug, serde::Deserialize)]
pub struct ConvertRequest {
    /// 源文件的 plain token。
    pub token: String,
    /// 目标容器：`mp4` / `mov` / `mkv`。
    pub container: String,
    /// 是否 faststart。
    pub faststart: bool,
    /// 重新编码参数。`None` 表示只转封装。
    pub encode: Option<EncodeRequest>,
    /// 是否为了进 MP4 而把 ASS 转成 mov_text（代价是丢失样式）。
    ///
    /// 只在源含 ASS/SSA 且目标是 MP4/MOV 时有意义。默认为真：目标容器是
    /// 用户先选的，为字幕样式擅自改容器会让「我选的 MP4 怎么变成 MKV 了」
    /// 更费解；代价写在界面的选项文案里。
    #[serde(default = "default_true")]
    pub ass_to_text: bool,
    /// 完全不要字幕。
    ///
    /// 与 `ass_to_text` 分开：那个是「样式还是兼容性」的取舍，这个是
    /// 「要不要字幕」。隐私场景里字幕内容本身可能泄露影片信息，
    /// 所以要给一个明确的关掉入口。
    #[serde(default)]
    pub drop_subtitles: bool,
}

const fn default_true() -> bool {
    true
}

/// 重新编码参数。
#[derive(Debug, serde::Deserialize)]
pub struct EncodeRequest {
    /// 编码器名，必须来自 `video_capabilities` 返回的列表。
    pub encoder: String,
    /// CRF。
    pub crf: u8,
    /// 目标高度，`None` 保持原样。
    pub height: Option<u32>,
    /// 目标帧率，`None` 保持原样。
    pub fps: Option<u32>,
}

/// 转换结果。
#[derive(Debug, serde::Serialize)]
pub struct ConvertResult {
    /// 产物路径。加密流程拿它当输入。
    pub path: String,
    /// 产物的 plain token。
    ///
    /// 必须回给前端：预览产物、以及之后删除它都要用 token 而不是路径。
    /// 只给路径的话前端就得把路径传回来，那正是 token 机制要避免的事。
    pub token: Option<String>,
    /// 产物字节数。
    pub size: u64,
    /// 源文件字节数，供界面显示「省了多少」。
    pub original_size: u64,
    /// FFmpeg 的警告。
    pub warnings: Vec<String>,
    /// 音轨实际怎么处理的。
    pub audio_plan: String,
    /// 字幕实际怎么处理的：`none` / `copy` / `to_mov_text` / `drop`。
    ///
    /// 回传而不是让前端按请求推断：真实计划由源文件的实际字幕类型决定，
    /// 用户选了「转文本」但源里是位图时仍然只能丢，界面要如实说出来。
    pub subtitle_plan: String,
}

/// 执行转换。
///
/// # Errors
///
/// - `unknown_file`：token 未登记
/// - `ffmpeg_unavailable` / `encoder_unavailable`：能力不足
/// - `bad_container`：容器名不认得
/// - `convert_probe_failed`：读不出源文件里有哪些音轨和字幕
/// - `convert_failed`：FFmpeg 失败
#[tauri::command]
pub async fn convert_video(
    state: tauri::State<'_, Shared>,
    req: ConvertRequest,
) -> CmdResult<ConvertResult> {
    let Some(src) = state.plain.resolve(&req.token) else {
        return Err(CmdError::code("unknown_file"));
    };
    if !src.is_file() {
        return Err(CmdError::code("unknown_file"));
    }

    let container = match req.container.as_str() {
        "mp4" => Container::Mp4,
        "mov" => Container::Mov,
        "mkv" => Container::Mkv,
        _ => return Err(CmdError::code("bad_container")),
    };

    // 在真正开工前校验能力。
    //
    // 这一步不能省：前端的按钮状态是上一次探测的结果，用户可能在对话框
    // 开着的时候换掉了 FFmpeg。等 FFmpeg 自己报 "Unknown encoder" 的话，
    // 一是错误信息对用户没有意义，二是对大文件而言那已经是几分钟之后。
    let caps = omy_media::capabilities();
    if !caps.has_ffmpeg {
        return Err(CmdError::code("ffmpeg_unavailable"));
    }
    if let Some(e) = &req.encode
        && !caps.video_encoders.iter().any(|x| x == &e.encoder) {
            return Err(CmdError::with(
                "encoder_unavailable",
                serde_json::json!({ "encoder": e.encoder }),
            ));
        }

    let handle: Shared = std::sync::Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let original_size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);

        // 音轨与字幕的计划都要按**实际的**源文件算，不能信前端传过来的：
        // 对话框开着的时候文件可能被替换，而更常见的是前端的判断本来就
        // 和后端不一致。一次探测同时拿两样，不要探两遍
        //
        // 探测失败就不转。当成「没有音轨、没有字幕」接着转的话，它们会被悄悄丢掉，
        // 用户往往在删了原片之后才发现
        let probed = omy_media::probe::probe(omy_media::probe::Source::Path(&src))
            .map_err(|_| CmdError::code("convert_probe_failed"))?;
        let audio_codecs: Vec<String> = probed.audio.iter().map(|a| a.codec.clone()).collect();
        let sub_codecs: Vec<String> = probed.subtitles.iter().map(|s| s.codec.clone()).collect();

        let plan = omy_media::convert::plan_audio(
            container,
            &audio_codecs,
            caps.can_encode_aac(),
        );
        let sub_plan = if req.drop_subtitles {
            omy_media::convert::SubtitlePlan::Drop
        } else {
            omy_media::convert::plan_subtitles(container, &sub_codecs, req.ass_to_text)
        };

        let out = temp_output(&src, container.extension());
        // 开工前就登记：转到一半锁定或退出时，半成品也是明文，要能找到它
        let pending = handle.converted.begin(&out);

        let opts = ConvertOptions {
            container,
            audio: plan.clone(),
            subtitles: sub_plan,
            source_video: probed.primary_video().map(|v| v.codec.clone()),
            faststart: req.faststart,
            video_encode: req.encode.as_ref().map(|e| VideoEncode {
                encoder: e.encoder.clone(),
                crf: e.crf,
                height: e.height,
                fps: e.fps,
            }),
        };

        let r = omy_media::convert::convert_cancellable(&src, &out, &opts, Some(pending.flag()))
            .map_err(|e| match e {
                omy_media::MediaError::Cancelled => CmdError::code("convert_cancelled"),
                _ => CmdError::code("convert_failed"),
            })?;
        // 取消可能正好落在转换结束的那一刻，此时产物完整但没人要了
        if !pending.finish() {
            return Err(CmdError::code("convert_cancelled"));
        }

        // 产物要登记进 token 表，否则前端无法预览它，加密流程也拿不到。
        // 不登记的话这个文件对前端等于不存在
        let token = handle.plain.register(&r.path);

        Ok(ConvertResult {
            path: r.path.to_string_lossy().into_owned(),
            token,
            size: r.size,
            original_size,
            warnings: r.warnings,
            audio_plan: plan_name(&plan).to_owned(),
            subtitle_plan: sub_plan_name(sub_plan).to_owned(),
        })
    })
    .await
    .map_err(|_| CmdError::code("internal"))?
}

/// 给转换产物起一个不会撞车的临时路径。
///
/// 放在源文件同目录（理由见模块注释）。加时间戳是因为用户可能对同一个
/// 文件试几种设置，固定名字会让第二次覆盖第一次——而第一次的产物此时
/// 可能正在被预览。
fn temp_output(src: &std::path::Path, ext: &str) -> PathBuf {
    let dir = src.parent().map_or_else(std::env::temp_dir, PathBuf::from);
    let stem = src
        .file_stem()
        .map_or_else(|| String::from("video"), |s| s.to_string_lossy().into_owned());
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    dir.join(format!(".omytmp-{stem}-{ts}.{ext}"))
}

/// 本次运行产生、还没清掉的转换中间文件。
///
/// 这些是完整的明文视频，放在用户自己的目录里，而 macOS 与 Linux 默认不显示
/// 点开头的文件——漏删一个，用户以为已经加密并删掉的片子就还在原处。
/// 所以由后端记账，在加密成功、取消、锁定、退出四处清理，不指望前端每条
/// 关闭路径都记得调用。
///
/// 删除只认这张表里的路径，不认文件名前缀：表里只可能有我们自己建的文件，
/// 前端递什么过来都删不到别的东西。
#[derive(Default)]
pub struct ConvertedFiles {
    /// 路径 → 正在转换时的取消标志；转完后为 `None`。
    inner: Mutex<HashMap<PathBuf, Option<Arc<AtomicBool>>>>,
}

/// 一次正在进行的转换。没有调用 [`Pending::finish`] 就被丢弃时视为失败，
/// 登记随之撤销（半成品由 omy-media 负责删）。
pub struct Pending<'a> {
    owner: &'a ConvertedFiles,
    path: PathBuf,
    cancel: Arc<AtomicBool>,
}

impl Pending<'_> {
    fn flag(&self) -> &AtomicBool {
        &self.cancel
    }

    /// 转换成功结束。返回假表示期间已被取消，产物已删。
    fn finish(self) -> bool {
        // 先改登记再看标志：反过来的话，取消落在两步之间就两头都不删
        self.owner.with(|m| m.insert(self.path.clone(), None));
        if self.cancel.load(Ordering::SeqCst) {
            self.owner.discard(&self.path);
            return false;
        }
        true
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.owner.with(|m| {
            if m.get(&self.path).is_some_and(Option::is_some) {
                m.remove(&self.path);
            }
        });
    }
}

impl ConvertedFiles {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<PathBuf, Option<Arc<AtomicBool>>>) -> T) -> T {
        // 锁中毒也照样清理：表里只有路径，不存在「状态不一致」，不清才危险
        f(&mut self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    fn begin(&self, path: &Path) -> Pending<'_> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.with(|m| m.insert(path.to_path_buf(), Some(Arc::clone(&cancel))));
        Pending { owner: self, path: path.to_path_buf(), cancel }
    }

    /// 删掉一个已转完的中间文件。返回它是否已经不在盘上。
    ///
    /// 不在表里的路径一律不碰，返回假。删不掉时留在表里，锁定或退出时再试。
    pub fn discard(&self, path: &Path) -> bool {
        if !self.with(|m| m.get(path).is_some_and(Option::is_none)) {
            return false;
        }
        let gone = match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if gone {
            self.with(|m| m.remove(path));
        }
        gone
    }

    /// 中止正在进行的转换。半成品由转换线程删，这里不等它。
    pub fn cancel_running(&self) {
        self.with(|m| {
            for flag in m.values().flatten() {
                flag.store(true, Ordering::SeqCst);
            }
        });
    }

    /// 全部清理：中止正在进行的，删掉已转完的。
    pub fn discard_all(&self) {
        self.cancel_running();
        let ready: Vec<PathBuf> =
            self.with(|m| m.iter().filter(|(_, v)| v.is_none()).map(|(k, _)| k.clone()).collect());
        for p in ready {
            self.discard(&p);
        }
    }

    /// 退出前调用：清理，并等正在进行的转换真正停下。
    ///
    /// 不等的话进程先没了，FFmpeg 作为子进程继续把明文写完，也没人删。
    /// 转换线程每 20 毫秒看一次标志，两秒足够；超时也照常退出。
    pub fn discard_all_and_wait(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            self.discard_all();
            if self.with(|m| m.values().all(Option::is_none)) || std::time::Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// 丢弃转换产物；不给 token 则中止正在进行的转换。
///
/// 中途取消时前端手里还没有产物的 token，只能用后一种。
///
/// # Errors
///
/// - `unknown_file`：token 未登记
/// - `converted_not_removed`：不是我们生成的中间文件，或删不掉
#[tauri::command]
pub async fn discard_converted(
    state: tauri::State<'_, Shared>,
    token: Option<String>,
) -> CmdResult<()> {
    let Some(token) = token else {
        state.converted.cancel_running();
        return Ok(());
    };
    let Some(path) = state.plain.resolve(&token) else {
        return Err(CmdError::code("unknown_file"));
    };
    if state.converted.discard(&path) {
        Ok(())
    } else {
        Err(CmdError::code("converted_not_removed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("omy-conv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 转完的产物在清理时要被删掉。
    ///
    /// 不这样会怎样：用户目录里留下一份完整的明文视频，而且默认看不见。
    #[test]
    fn finished_conversions_are_removed_on_cleanup() {
        let d = scratch("ready");
        let out = d.join(".omytmp-a-1.mp4");
        let reg = ConvertedFiles::default();
        let p = reg.begin(&out);
        std::fs::write(&out, b"plain").unwrap();
        assert!(p.finish());
        assert!(out.exists(), "转完还没加密，这时不能删");
        reg.discard_all();
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 只删登记过的路径，名字像中间文件也不行。
    ///
    /// 不这样会怎样：路径来自前端，一段注入的脚本就能拿它删用户的文件。
    #[test]
    fn unregistered_paths_are_never_deleted() {
        let d = scratch("foreign");
        let f = d.join(".omytmp-lookalike.mp4");
        std::fs::write(&f, b"x").unwrap();
        assert!(!ConvertedFiles::default().discard(&f));
        assert!(f.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 转换期间锁定或关闭对话框：标志要立起来，产物不能算数。
    ///
    /// 不这样会怎样：清理发生时产物还没登记完，转换线程随后把它交给一个
    /// 已经关掉的对话框，从此没人删。
    #[test]
    fn cancelling_a_running_conversion_discards_its_output() {
        let d = scratch("running");
        let out = d.join(".omytmp-a-1.mp4");
        let reg = ConvertedFiles::default();
        let p = reg.begin(&out);
        std::fs::write(&out, b"plain").unwrap();
        reg.discard_all();
        assert!(p.flag().load(Ordering::SeqCst), "FFmpeg 靠这个标志停下");
        assert!(!p.finish(), "取消后不能再把产物交给前端");
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 转换失败后登记要撤销，否则退出时会白等两秒。
    #[test]
    fn failed_conversion_leaves_no_record() {
        let reg = ConvertedFiles::default();
        drop(reg.begin(Path::new("/nonexistent/.omytmp-a-1.mp4")));
        assert!(reg.with(|m| m.is_empty()));
    }

    /// 临时文件名必须带 `.omytmp-` 前缀，残留时用户才认得出这是什么。
    ///
    /// 不这样断言会怎样：两处对「什么是中间文件」的定义会悄悄分叉，
    /// 结果是转换产物删不掉，在用户的视频目录里越积越多。
    #[test]
    fn temp_output_is_recognizable_as_temp() {
        let p = temp_output(std::path::Path::new("C:/v/movie.mov"), "mp4");
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".omytmp-"), "前缀不对: {name}");
        assert!(name.ends_with(".mp4"), "扩展名不对: {name}");
        assert!(name.contains("movie"), "看不出源文件是谁: {name}");
        // 与源文件同目录，避免跨盘拷贝
        assert_eq!(p.parent(), Some(std::path::Path::new("C:/v")));
    }

    /// 同一个源连续转两次不能撞名。
    ///
    /// 不这样断言会怎样：用户试完 1080p 又试 720p，第二次会覆盖第一次，
    /// 而第一个产物此时可能正被预览播放着。
    #[test]
    fn repeated_conversions_do_not_collide() {
        let a = temp_output(std::path::Path::new("C:/v/movie.mov"), "mp4");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = temp_output(std::path::Path::new("C:/v/movie.mov"), "mp4");
        assert_ne!(a, b, "两次转换产生了同一个路径");
    }

    /// 计划名与枚举一一对应，前端按这几个字符串分支。
    #[test]
    fn plan_names_are_stable() {
        use AudioPlan::{Copy, Drop, ToAac};
        for (plans, name) in [
            (&[][..], "copy"),
            (&[Copy], "copy"),
            (&[Copy, ToAac], "to_aac"),
            (&[Copy, Drop], "partial"),
            (&[Drop, Drop], "drop"),
        ] {
            assert_eq!(plan_name(plans), name);
        }
    }
}
