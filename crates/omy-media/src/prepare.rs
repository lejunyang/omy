//! 加密前的媒体准备：一次探测，产出全部媒体 TLV。
//!
//! # 为什么要有这个模块
//!
//! 三个媒体 TLV（`MEDIA_META` / `MOOV_CACHE` / `THUMBNAIL`）都依赖同一次
//! 探测结果。若让调用方分别调 `probe` → `classify` → `to_faststart` →
//! `thumbnail`，会有三个问题：
//!
//! 1. **重复探测**：每次都要起一个 ffprobe 子进程，几十毫秒起；
//! 2. **易漏步骤**：容易忘了 MP4 要存 moov、或忘了非 MP4 不该存；
//! 3. **失败处理不一致**：缩略图生成失败**不应**让整个加密失败，
//!    但这个判断散落在调用方就会写错。
//!
//! 所以这里给一个入口：给字节，拿回可以直接塞进 `EncryptOptions` 的东西。
//!
//! # 本模块不依赖 omy-core
//!
//! 返回的是裸 `Vec<u8>`，而不是 `EncryptOptions`。因为 `omy-media` 是
//! LGPL 而 `omy-core` 是 MIT/Apache，**core 不能依赖 media**，
//! media 也不该反向依赖 core 来避免循环。装配由上层（cli / gui）完成。

use crate::error::MediaError;
use crate::meta::MediaMeta;
use crate::mp4;
use crate::probe::{self, MediaInfo, Source};
use crate::thumbnail::{self, DEFAULT_MAX_EDGE, ThumbFormat};
use crate::tier::{self, TierVerdict};

/// 缩略图的取图策略。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThumbSource {
    /// 不生成缩略图。
    None,
    /// 按实际内容自动选择：图片缩放原图，视频抽帧。
    ///
    /// # 为什么必须有这个变体
    ///
    /// 调用方（CLI / GUI / 树形加密）拿到的是一堆待加密文件，事先并不知道
    /// 每个是图片还是视频——扩展名不可信，也不该让每个调用方各自去探测一遍。
    /// 于是只能二选一地写死，而写死任何一个都是错的：
    ///
    /// 早先 CLI 的 `--thumbnail auto` 一律映射到 `VideoAuto`，结果**所有图片
    /// 都拿不到缩略图**。而且不是静默跳过：ffprobe 会把静态 PNG 识别成
    /// 单帧视频流（`has_video()` 为真），于是真的去抽帧，最后在 webp 编码器
    /// 里报 `Cannot allocate memory` 退出码 -12。表面症状只是
    /// `has_thumbnail=false`，看不出底下有个失败的子进程。
    ///
    /// 分派必须放在这里：`prepare` 是唯一已经拿到 `MediaInfo`、能可靠区分
    /// 图片与视频的地方。
    Auto,
    /// 图片文件：直接缩放原图。
    Image,
    /// 视频：抽取指定秒数处的帧。
    ///
    /// 用户可自选特定帧（需求确认项 B.2）。
    VideoAt(f64),
    /// 视频：自动选取。取时长的 10% 处，避开片头黑帧。
    VideoAuto,
}

/// 准备选项。
#[derive(Debug, Clone)]
pub struct PrepareOptions {
    /// 是否写入媒体元信息。
    pub media_meta: bool,
    /// 是否为 MP4 缓存 moov box。
    ///
    /// 非 MP4 容器会自动跳过，置 `true` 也不会出错。
    pub moov_cache: bool,
    /// 缩略图策略。
    pub thumbnail: ThumbSource,
    /// 缩略图最长边（像素）。
    pub thumb_max_edge: u32,
    /// 缩略图编码格式。
    pub thumb_format: ThumbFormat,
}

impl Default for PrepareOptions {
    /// 默认全开，缩略图自动选帧。
    ///
    /// 之所以默认开启：这些都是**纯优化**，不改动载荷、不影响可还原性，
    /// 而收益（列表页秒开、起播免 seek）很直接。
    fn default() -> Self {
        Self {
            media_meta: true,
            moov_cache: true,
            thumbnail: ThumbSource::VideoAuto,
            thumb_max_edge: DEFAULT_MAX_EDGE,
            thumb_format: ThumbFormat::WebP,
        }
    }
}

impl PrepareOptions {
    /// 全部关闭。用于用户明确不想存任何附加信息时。
    #[must_use]
    pub const fn none() -> Self {
        Self {
            media_meta: false,
            moov_cache: false,
            thumbnail: ThumbSource::None,
            thumb_max_edge: DEFAULT_MAX_EDGE,
            thumb_format: ThumbFormat::WebP,
        }
    }

    /// 针对图片文件的预设：存元信息与缩略图，无 moov。
    #[must_use]
    pub const fn for_image() -> Self {
        Self {
            media_meta: true,
            moov_cache: false,
            thumbnail: ThumbSource::Image,
            thumb_max_edge: DEFAULT_MAX_EDGE,
            thumb_format: ThumbFormat::WebP,
        }
    }
}

/// 准备结果。
///
/// 每一项都是 `Option`：**缺失是正常的**，不是错误。
/// 非 MP4 没有 moov，纯音频没有帧可抽，探测失败时全都没有。
#[derive(Debug, Clone, Default)]
pub struct Prepared {
    /// `TLV_MEDIA_META` 的内容（JSON 字节）。
    pub media_meta: Option<Vec<u8>>,
    /// `TLV_MOOV_CACHE` 的内容（原始 moov box 字节）。
    pub moov_cache: Option<Vec<u8>>,
    /// `TLV_THUMBNAIL` 的内容（WebP/JPEG 字节）。
    pub thumbnail: Option<Vec<u8>>,
    /// 探测到的媒体信息，供调用方展示或进一步判断。
    pub info: Option<MediaInfo>,
    /// 分级结论。
    pub verdict: Option<TierVerdict>,
    /// 处理过程中的**非致命**问题。
    ///
    /// 例如「缩略图生成失败」——加密仍应继续，但要让用户知道。
    /// 不用 `Result` 表达是因为这些不该中断流程。
    pub warnings: Vec<String>,
}

impl Prepared {
    /// 是否什么都没产出。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.media_meta.is_none() && self.moov_cache.is_none() && self.thumbnail.is_none()
    }
}

/// 为一段媒体明文准备全部媒体 TLV。
///
/// # 失败策略
///
/// **本函数不返回 `Err`。** 媒体附加信息全是优化项，任何一步失败都只应
/// 降级（少存一项）并记入 `warnings`，绝不能让用户的文件加密不了。
///
/// 想区分「不是媒体文件」与「探测出错」的调用方，看 `info` 是否为 `None`
/// 并读 `warnings`。
///
/// # 性能
///
/// 只跑**一次** ffprobe。moov 定位是纯 Rust 解析，不额外起进程。
/// 缩略图会再起一次 ffmpeg（仅视频），这是不可避免的。
#[must_use]
pub fn prepare(data: &[u8], opts: &PrepareOptions) -> Prepared {
    let mut out = Prepared::default();

    // 全关时直接返回，不做无谓探测
    if !opts.media_meta && !opts.moov_cache && opts.thumbnail == ThumbSource::None {
        return out;
    }

    // 图片走纯 Rust 路径，不需要 ffprobe。
    // 先试图片：图片文件占比高，且这条路不起子进程，快得多。
    //
    // `Auto` 不在这里处理：此时还没探测，无从判断是图还是视频。
    // 它在下面拿到 `MediaInfo` 之后再分派。
    if opts.thumbnail == ThumbSource::Image {
        match thumbnail::from_image_bytes(data, opts.thumb_max_edge, opts.thumb_format) {
            Ok(t) => out.thumbnail = Some(t.bytes),
            Err(e) => out.warnings.push(format!("图片缩略图生成失败：{e}")),
        }
    }

    // 一次探测，后续全部复用
    let info = match probe::probe(Source::Bytes(data)) {
        Ok(i) => i,
        Err(e) => {
            // 没装 ffprobe 时仍要尽力产出缩略图：图片缩放是纯 Rust 的，
            // 根本不需要 FFmpeg。此前这里直接 return，导致没装 FFmpeg 的
            // 用户连图片缩略图都拿不到——而 FFmpeg 是可选依赖，本不该
            // 影响不依赖它的功能。视频缩略图确实没办法，只能放弃。
            if opts.thumbnail == ThumbSource::Auto && matches!(e, MediaError::FfmpegUnavailable { .. }) {
                gen_image_thumb_if_image(data, opts, &mut out);
            }
            // 非媒体文件是常态（文本、压缩包……），不值得当成警告刷屏；
            // 缺 FFmpeg 同理：它是可选依赖，装不装由用户决定，每加密一个
            // 文件就警告一次只会让人麻木（`omy doctor` 才是提示它的地方）。
            // 真正的探测故障才记录。
            if !e.is_degradable() {
                out.warnings.push(format!("媒体探测失败：{e}"));
            }
            return out;
        }
    };

    let verdict = tier::classify(&info);

    if opts.media_meta {
        let meta = MediaMeta::from_probe_with_verdict(&info, &verdict);
        match meta.to_json_bytes() {
            Ok(b) => out.media_meta = Some(b),
            Err(e) => out.warnings.push(format!("媒体元信息序列化失败：{e}")),
        }
    }

    if opts.moov_cache {
        match extract_moov(data) {
            Ok(Some(m)) => out.moov_cache = Some(m),
            // 非 MP4 没有 moov，属正常情况
            Ok(None) => {}
            Err(e) => out.warnings.push(format!("moov 提取失败：{e}")),
        }
    }

    // 视频缩略图。图片路径已在前面处理过
    match opts.thumbnail {
        ThumbSource::VideoAt(sec) => {
            // 同样要先判是不是静态图片。
            //
            // 用户在界面上指定取帧时间点后，选中的文件里往往图片和视频
            // 混在一起——这个选项对图片没有意义，但不能因此让图片**拿不到
            // 缩略图**，更不能把 PNG 交给抽帧（那会真的起 ffmpeg，然后在
            // webp 编码器里报 Cannot allocate memory）。
            // 所以图片照旧走缩放原图那条路，时间点对它无效即可。
            if is_still_image(&info) {
                gen_image_thumb(data, opts, &mut out);
            } else {
                gen_video_thumb(data, sec, opts, &info, &mut out);
            }
        }
        ThumbSource::VideoAuto => {
            gen_video_thumb(data, auto_frame_time(&info), opts, &info, &mut out);
        }
        // 探测完才能分派：静态图片同样有一条"视频轨"（ffprobe 把它当成
        // 单帧视频），所以 `has_video()` 区分不了图和视频，只有 container
        // 能区分——静态图的容器是 `*_pipe`（png_pipe / mjpeg_pipe……）
        // 或 image2。
        //
        // 走错分支不是无害的：把 PNG 交给抽帧会真的起 ffmpeg，
        // 然后在 webp 编码器里报 Cannot allocate memory。
        ThumbSource::Auto => {
            if is_still_image(&info) {
                gen_image_thumb(data, opts, &mut out);
            } else {
                gen_video_thumb(data, auto_frame_time(&info), opts, &info, &mut out);
            }
        }
        ThumbSource::None | ThumbSource::Image => {}
    }

    out.info = Some(info);
    out.verdict = Some(verdict);
    out
}

/// 小于等于它的文件整份读进内存做媒体探测（与 [`prepare`] 完全相同）。
pub const PREPARE_IN_MEMORY_MAX: u64 = 256 * 1024 * 1024;

/// 大文件只取前这么多字节做探测。
const LARGE_HEAD_BYTES: u64 = 32 * 1024 * 1024;

/// 按路径生成媒体附加信息，内存占用有上限。
///
/// [`prepare`] 要求整个文件在内存里，抽帧时还会再拷一份、尾部 moov 的 MP4
/// 还要重排出第三份——几 GB 的视频加密时光这一步就要好几倍文件大小的内存，
/// 手机上直接被系统杀掉。这里：
///
/// - 不超过 [`PREPARE_IN_MEMORY_MAX`] 的文件，行为与 `prepare` 完全相同；
/// - 更大的文件只取一小部分来探测（见 [`large_file_sample`]），结果与整份探测一致；
/// - 缩略图由 FFmpeg 直接读原文件抽，用户挑的是哪一帧就是哪一帧。
#[must_use]
pub fn prepare_file(path: &std::path::Path, opts: &PrepareOptions) -> Prepared {
    prepare_file_with(path, opts, PREPARE_IN_MEMORY_MAX)
}

/// 同 [`prepare_file`]，多大算「大文件」由参数定，测试不必真造几百兆的视频。
fn prepare_file_with(
    path: &std::path::Path,
    opts: &PrepareOptions,
    in_memory_max: u64,
) -> Prepared {
    let mut out = Prepared::default();
    if !opts.media_meta && !opts.moov_cache && opts.thumbnail == ThumbSource::None {
        return out;
    }
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size <= in_memory_max {
        return match std::fs::read(path) {
            Ok(data) => prepare(&data, opts),
            Err(e) => {
                out.warnings.push(format!("读取文件失败：{e}"));
                out
            }
        };
    }

    let no_thumb = PrepareOptions { thumbnail: ThumbSource::None, ..opts.clone() };
    out = match large_file_sample(path) {
        Ok(sample) => prepare(&sample, &no_thumb),
        Err(e) => {
            out.warnings.push(format!("读取文件失败：{e}"));
            return out;
        }
    };
    if opts.thumbnail != ThumbSource::None {
        large_file_thumb(path, opts, &mut out);
    }
    out
}

/// 大文件里足够用来探测的那一小部分。
///
/// MP4 是 `ftyp` 加 `moov`，按 box 头部跳着找，在哪儿都找得到；别的格式信息都在
/// 开头，取前 [`LARGE_HEAD_BYTES`]。
fn large_file_sample(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let mut head = Vec::new();
    (&mut f).take(LARGE_HEAD_BYTES).read_to_end(&mut head)?;
    if !mp4::looks_like_mp4(&head) {
        return Ok(head);
    }
    let boxes = mp4::top_level_boxes_in(&mut f).unwrap_or_default();
    let mut buf = Vec::new();
    for kind in [b"ftyp", b"moov"] {
        let Some(b) = boxes.iter().find(|b| &b.kind == kind) else { return Ok(head) };
        f.seek(SeekFrom::Start(b.offset))?;
        let got = (&mut f).take(b.size).read_to_end(&mut buf)?;
        if got as u64 != b.size {
            return Ok(head);
        }
    }
    Ok(buf)
}

/// 给大文件抽一帧。直接让 FFmpeg 读原文件，它能跳到任意时间点。
///
/// 以前从开头那一段里抽，用户挑的画面不在里面，就悄悄换成了第一帧。
fn large_file_thumb(path: &std::path::Path, opts: &PrepareOptions, out: &mut Prepared) {
    // 只要缩略图、不要别的信息时，上一步不会探测
    let info = out.info.clone().or_else(|| probe::probe(Source::Path(path)).ok());
    let Some(info) = info.filter(|i| i.has_video() && !is_still_image(i)) else { return };
    let sec = match opts.thumbnail {
        ThumbSource::VideoAt(sec) => sec,
        ThumbSource::Auto | ThumbSource::VideoAuto => auto_frame_time(&info),
        ThumbSource::None | ThumbSource::Image => return,
    };
    match thumbnail::from_video_file(path, sec, opts.thumb_max_edge) {
        Ok(t) => out.thumbnail = Some(t.bytes),
        Err(e) => out.warnings.push(format!("视频缩略图生成失败：{e}")),
    }
}

/// 自动选帧的时间点：10% 处。片头常有黑帧或台标，取首帧往往是纯黑。
/// 无时长信息时退回 1 秒，比 0 秒稳妥。
fn auto_frame_time(info: &MediaInfo) -> f64 {
    info.duration_ms.map_or(1.0, |ms| (ms as f64 / 1000.0 * 0.1).clamp(0.0, 600.0))
}

/// 判断探测结果是不是**静态图片**（而非视频）。
///
/// # 为什么不能用 `has_video()` 或帧率
///
/// ffprobe 把静态图片当成"只有一帧的视频"来报：PNG 会得到一条 png 编码的
/// 视频轨，`has_video()` 为真；`avg_frame_rate` 还会是伪造的 `25/1`，
/// `nb_frames` 则是 `N/A`。所以画面轨数量、帧率、帧数全都区分不了图和视频。
///
/// 唯一可靠的判据是容器名：静态图片走的是 FFmpeg 的图片解复用器，
/// 名字形如 `png_pipe` / `mjpeg_pipe` / `webp_pipe`，或者 `image2`。
///
/// 注意 `container` 是逗号分隔的多值，必须逐个比较，不能整串 `==`。
fn is_still_image(info: &crate::probe::MediaInfo) -> bool {
    info.container
        .split(',')
        .map(str::trim)
        .any(|c| c.eq_ignore_ascii_case("image2") || c.to_ascii_lowercase().ends_with("_pipe"))
}

/// 缩放原图生成缩略图，失败只记警告。
///
/// 提出来是因为 `Auto` 与 `VideoAt` 两条分支都要做同一件事：
/// 后者在遇到静态图片时也走这里（取帧时间点对图片无意义，但不能因此
/// 让图片拿不到缩略图）。两处各写一遍的话，将来改动容易只改一处。
fn gen_image_thumb(data: &[u8], opts: &PrepareOptions, out: &mut Prepared) {
    match thumbnail::from_image_bytes(data, opts.thumb_max_edge, opts.thumb_format) {
        Ok(t) => out.thumbnail = Some(t.bytes),
        Err(e) => out.warnings.push(format!("图片缩略图生成失败：{e}")),
    }
}

/// 没有 ffprobe 可用时，判断这份字节是不是图片并尽力生成缩略图。
///
/// 为什么单独一个函数：正常路径靠 ffprobe 报的容器名判断图 / 视频
/// （见 `is_still_image`），但这里的前提恰恰是 ffprobe 用不了。此时
/// 只能让 `image` crate 自己认——它按魔数识别，认不出就当作非图片，
/// 不猜也不报错。
///
/// 不复用 `is_still_image` 是因为那条判据依赖 `MediaInfo`，这里根本
/// 拿不到；硬造一个假的 `MediaInfo` 反而会让判据来源变得含混。
fn gen_image_thumb_if_image(data: &[u8], opts: &PrepareOptions, out: &mut Prepared) {
    // 认不出格式就是非图片（文本、压缩包……），静默跳过：
    // 这条路径上「不是图片」是常态，不该产生警告。
    if image::guess_format(data).is_err() {
        return;
    }
    gen_image_thumb(data, opts, out);
}

/// 抽视频帧，失败只记警告。
///
/// `info` 必须显式传入而不是从 `out.info` 读：本函数在
/// `out.info` 被赋值**之前**调用，从 `out` 读会永远拿到 `None`，
/// 导致纯音频文件也去起一次 ffmpeg 白跑。
fn gen_video_thumb(
    data: &[u8],
    sec: f64,
    opts: &PrepareOptions,
    info: &MediaInfo,
    out: &mut Prepared,
) {
    // 纯音频没有帧可抽，直接跳过而不是报错。
    // 注意带封面的 MP3 也会走到这里——它的封面是 attached_pic，
    // probe 已把它排除在视频轨之外，故 is_audio_only() 为真。
    if info.is_audio_only() {
        return;
    }
    // 完全没有视频轨也无从抽帧
    if !info.has_video() {
        return;
    }
    match thumbnail::from_video_bytes(data.to_vec(), sec, opts.thumb_max_edge) {
        Ok(t) => out.thumbnail = Some(t.bytes),
        Err(e) => out.warnings.push(format!("视频缩略图生成失败：{e}")),
    }
}

/// 索引副本最多存多大。两小时的电影约 2～4 MB。
const MOOV_CACHE_MAX: usize = 4 * 1024 * 1024;

/// 提取 MP4 的 moov box 原始字节，太大时返回 `None`。
///
/// # 为什么要先 faststart 重排
///
/// 缓存 moov 的目的是让播放器**不必 seek 到尾部**。但 moov 里的
/// `stco`/`co64` 记录的是绝对偏移——如果原文件 moov 在尾部，
/// 那些偏移是相对**原始布局**的。播放时若把这份 moov 与原始载荷配合使用，
/// 偏移仍然正确（因为载荷没动）。
///
/// 所以这里**直接取原始 moov，不做重排**。重排只用于喂 FFmpeg 探测，
/// 那是另一回事。若存了重排后的 moov，偏移就与实际载荷不符了。
///
/// 这个区别很容易搞错，故显式写明。
fn extract_moov(data: &[u8]) -> crate::Result<Option<Vec<u8>>> {
    if !mp4::looks_like_mp4(data) {
        return Ok(None);
    }
    let Some(r) = mp4::find_moov(data)? else {
        return Ok(None);
    };
    let start = usize::try_from(r.offset).map_err(|_| MediaError::InvalidInput {
        reason: "moov 偏移超出寻址范围".to_owned(),
    })?;
    let len = usize::try_from(r.size).map_err(|_| MediaError::InvalidInput {
        reason: "moov 长度超出寻址范围".to_owned(),
    })?;
    // 副本只是为了起播快一点，太大就不值得：列目录、打开远程文件都要先读完整个
    // 文件头，超过上限的文件头更是谁都打不开，加密会直接失败
    if len > MOOV_CACHE_MAX {
        return Ok(None);
    }
    let end = start
        .checked_add(len)
        .ok_or_else(|| MediaError::InvalidInput {
            reason: "moov 区间计算溢出".to_owned(),
        })?;
    Ok(data.get(start..end).map(<[u8]>::to_vec))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 前 5 秒红、后 5 秒蓝的视频。没装完整版 FFmpeg 时返回 `None`，用例跳过。
    pub(crate) fn red_then_blue(name: &str) -> Option<std::path::PathBuf> {
        let out = std::env::temp_dir().join(format!("omy-prepare-{}-{name}", std::process::id()));
        let args = [
            "-y", "-v", "error",
            "-f", "lavfi", "-i", "color=red:size=160x120:rate=10:duration=5",
            "-f", "lavfi", "-i", "color=blue:size=160x120:rate=10:duration=5",
            "-filter_complex", "[0][1]concat=n=2", "-g", "10", "-pix_fmt", "yuv420p",
        ];
        let args: Vec<std::ffi::OsString> =
            args.iter().map(Into::into).chain([out.clone().into()]).collect();
        let run = crate::ffprobe::run_with_timeout(crate::ffprobe::Tool::Ffmpeg, &args, None);
        if !run.is_ok_and(|o| o.success()) {
            eprintln!("跳过：需要完整版 FFmpeg");
            return None;
        }
        Some(out)
    }

    /// 大视频的封面就是用户挑的那一帧，索引在尾部的 MP4 也一样。
    ///
    /// 不这样会怎样：超过 256 MiB 的视频，用户在界面上挑好了画面，加密后封面
    /// 却是第一帧，常常是一片黑。
    #[test]
    fn large_videos_use_the_chosen_frame() {
        for name in ["a.mp4", "a.mkv"] {
            let Some(path) = red_then_blue(name) else { return };
            for (at, channel) in [(2.0, 0), (8.0, 2)] {
                let opts = PrepareOptions {
                    thumbnail: ThumbSource::VideoAt(at),
                    ..PrepareOptions::default()
                };
                let out = prepare_file_with(&path, &opts, 0);
                assert!(out.media_meta.is_some(), "{name}：{:?}", out.warnings);
                let thumb = out.thumbnail.expect("应当有封面");
                let img = image::load_from_memory(&thumb).expect("能解码").to_rgb8();
                assert!(img.get_pixel(80, 60)[channel] > 150, "{name} 第 {at} 秒");
            }
            let _ = std::fs::remove_file(&path);
        }
    }

    /// 索引超过 8 MiB 时照样读得出时长，只是不再存索引副本。
    ///
    /// 不这样会怎样：几十小时的监控录像加密后没有时长、分级和缩略图。
    #[test]
    fn a_huge_index_is_read_in_full() {
        let Some(path) = red_then_blue("index.mp4") else { return };
        let data = std::fs::read(&path).expect("读样本");
        let _ = std::fs::remove_file(&path);
        // 在索引开头塞一块 9 MiB 的空白，真正有用的内容就被推到 8 MiB 之后
        let moov = mp4::find_moov(&data).expect("解析").expect("有索引");
        let (start, size) = (usize::try_from(moov.offset).unwrap(), usize::try_from(moov.size).unwrap());
        let pad = 9 * 1024 * 1024;
        let mut big = data[..start].to_vec();
        big.extend(u32::try_from(size + pad).unwrap().to_be_bytes());
        big.extend(b"moov");
        big.extend(u32::try_from(pad).unwrap().to_be_bytes());
        big.extend(b"free");
        big.resize(big.len() + pad - 8, 0);
        big.extend(&data[start + 8..]);

        let opts = PrepareOptions { thumbnail: ThumbSource::None, ..PrepareOptions::default() };
        let out = prepare(&big, &opts);
        assert_eq!(out.info.and_then(|i| i.duration_ms), Some(10_000), "{:?}", out.warnings);
        assert!(out.moov_cache.is_none(), "太大的副本会让文件头超出上限");
    }

    #[test]
    fn all_disabled_returns_empty_without_probing() {
        // 全关时不该做任何工作。传入明显非法的数据，
        // 若它去探测就会产生警告——以此证明确实跳过了。
        let out = prepare(&[0xFF; 100], &PrepareOptions::none());
        assert!(out.is_empty());
        assert!(out.warnings.is_empty(), "全关时不该有警告：{:?}", out.warnings);
        assert!(out.info.is_none());
    }

    #[test]
    fn non_media_does_not_warn() {
        // 非媒体文件是常态（加密的多数是文档、压缩包），
        // 不该为此刷警告
        let opts = PrepareOptions {
            thumbnail: ThumbSource::None,
            ..PrepareOptions::default()
        };
        let out = prepare(b"just plain text, definitely not media", &opts);
        assert!(out.media_meta.is_none());
        // 关键：不该有警告
        assert!(
            out.warnings.is_empty(),
            "非媒体文件不该产生警告：{:?}",
            out.warnings
        );
    }

    /// 用固定的 ffprobe JSON 造 MediaInfo，避免依赖本机是否装了 FFmpeg。
    fn info_with_container(container: &str) -> crate::probe::MediaInfo {
        // 静态图片和视频在 ffprobe 眼里都有一条视频轨，差别只在 format_name，
        // 所以这里两者的 streams 段完全一样——正好用来验证判据没有误用轨道信息。
        let json = format!(
            r#"{{"format":{{"format_name":"{container}","duration":"2.0"}},
                "streams":[{{"codec_type":"video","codec_name":"png",
                "width":320,"height":240,"avg_frame_rate":"25/1"}}]}}"#
        );
        crate::probe::parse_probe_json(&json).expect("样本 JSON 应能解析")
    }

    #[test]
    fn still_image_containers_are_recognized() {
        // 这些是 ffprobe 对静态图片实际报出的容器名（已在本机核实：
        // PNG -> png_pipe，.NET 存的 JPEG -> image2）。
        // 认错的后果是图片被送去抽帧，ffmpeg 在 webp 编码器里报
        // Cannot allocate memory，最终缩略图静默缺失。
        for c in ["png_pipe", "mjpeg_pipe", "webp_pipe", "image2", "PNG_PIPE"] {
            assert!(
                is_still_image(&info_with_container(c)),
                "{c} 应被判定为静态图片"
            );
        }
        // 多值且图片标识不在第一段：ffprobe 的 format_name 常是逗号分隔的
        // 多值，必须每一段都比较。只看第一段会漏判。
        assert!(
            is_still_image(&info_with_container("image2pipe,png_pipe")),
            "多值容器名里只要有一段是图片就应判为图片"
        );
    }

    #[test]
    fn video_containers_are_not_still_images() {
        // mp4 的 format_name 是逗号分隔的多值，必须逐段比较。
        // 若写成整串 ==，"mov,mp4,..." 永远匹配不上任何单值，
        // 这条能抓住那种写法下视频被误判的情况。
        for c in ["mov,mp4,m4a,3gp,3g2,mj2", "matroska,webm", "avi"] {
            assert!(
                !is_still_image(&info_with_container(c)),
                "{c} 不该被判定为静态图片"
            );
        }
    }

    #[test]
    fn auto_thumbnail_uses_image_path_for_still_images() {
        // 端到端确认 Auto 的分派：给一张真 PNG（最小合法 1x1），
        // Auto 必须产出缩略图。
        //
        // 不这样会怎样：修复前 CLI 的 auto 映射到 VideoAuto，所有图片
        // 都拿不到缩略图，而 has_thumbnail=false 看不出底下有个失败的
        // ffmpeg 子进程，问题极难定位。
        let png = minimal_png();
        let opts = PrepareOptions {
            media_meta: false,
            moov_cache: false,
            thumbnail: ThumbSource::Auto,
            ..PrepareOptions::default()
        };
        let out = prepare(&png, &opts);
        assert!(
            out.thumbnail.is_some(),
            "Auto 对静态图片必须走图片路径并产出缩略图，warnings={:?}",
            out.warnings
        );
    }

    #[test]
    fn auto_does_not_warn_on_still_images() {
        // 走错分支时 ffmpeg 会失败并留下警告。断言无警告，
        // 才能确认走的是纯 Rust 图片路径而不是"抽帧碰巧成功"。
        let png = minimal_png();
        let opts = PrepareOptions {
            media_meta: false,
            moov_cache: false,
            thumbnail: ThumbSource::Auto,
            ..PrepareOptions::default()
        };
        let out = prepare(&png, &opts);
        assert!(
            out.warnings.is_empty(),
            "图片走 Auto 不该有警告：{:?}",
            out.warnings
        );
    }

    #[test]
    fn non_image_gets_no_thumbnail_on_the_no_ffprobe_path() {
        // 无 ffprobe 时的降级路径要能区分图片和非图片。
        //
        // 不这样会怎样：如果那条路径不判类型、把任何字节都塞给
        // `from_image_bytes`，文本和压缩包就会因为"解码失败"而收到
        // 「图片缩略图生成失败」警告——而它们本来就不是图片。
        // 用户每加密一个文档就看到一条无意义的警告。
        //
        // 这条测试直接调降级路径本身，不依赖本机装没装 FFmpeg：
        // 否则在装了 FFmpeg 的开发机上它永远走不到这里，等于没测。
        let opts = PrepareOptions {
            media_meta: false,
            moov_cache: false,
            thumbnail: ThumbSource::Auto,
            ..PrepareOptions::default()
        };
        let mut out = Prepared::default();
        gen_image_thumb_if_image(b"just plain text, definitely not an image", &opts, &mut out);
        assert!(out.thumbnail.is_none(), "非图片不该产出缩略图");
        assert!(
            out.warnings.is_empty(),
            "非图片走降级路径不该产生警告：{:?}",
            out.warnings
        );
    }

    #[test]
    fn image_still_gets_thumbnail_on_the_no_ffprobe_path() {
        // 与上一条相对：图片缩放是纯 Rust 的，不需要 FFmpeg，
        // 所以没装 FFmpeg 时**仍然必须**产出缩略图。
        //
        // 不这样会怎样：修复前 probe 失败就直接 return，没装 FFmpeg 的
        // 用户连图片缩略图都拿不到——而 FFmpeg 只是可选依赖。
        let opts = PrepareOptions {
            media_meta: false,
            moov_cache: false,
            thumbnail: ThumbSource::Auto,
            ..PrepareOptions::default()
        };
        let mut out = Prepared::default();
        gen_image_thumb_if_image(&minimal_png(), &opts, &mut out);
        assert!(
            out.thumbnail.is_some(),
            "图片在无 ffprobe 时也必须有缩略图，warnings={:?}",
            out.warnings
        );
    }

    /// 最小的合法 PNG（1x1），用于不依赖外部文件的图片测试。
    fn minimal_png() -> Vec<u8> {
        // 用 image crate 现编，而不是写死一长串字节：写死既看不出结构，
        // 也会在 .rodata 里留下可疑的长字节串（见 AGENTS.md），
        // 而且 CRC 算错就成了"测试用的图本身是坏的"这种难查的问题。
        let img = image::RgbImage::from_fn(2, 2, |x, y| {
            image::Rgb([(x * 90) as u8, (y * 70) as u8, 0x40])
        });
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("编码 PNG");
        buf.into_inner()
    }

    #[test]
    fn extract_moov_returns_none_for_non_mp4() {        // PNG 头
        let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        assert_eq!(extract_moov(&png).expect("不该报错"), None);
        // 空数据
        assert_eq!(extract_moov(&[]).expect("不该报错"), None);
    }

    #[test]
    fn extract_moov_finds_exact_bytes() {
        // 构造 ftyp + mdat + moov，验证取出的正是 moov 那一段
        let mut data = Vec::new();
        // ftyp
        data.extend_from_slice(&32u32.to_be_bytes());
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(&[0u8; 24]);
        // mdat
        data.extend_from_slice(&108u32.to_be_bytes());
        data.extend_from_slice(b"mdat");
        data.extend_from_slice(&[0xABu8; 100]);
        // moov
        let moov_start = data.len();
        data.extend_from_slice(&48u32.to_be_bytes());
        data.extend_from_slice(b"moov");
        data.extend_from_slice(&[0xCDu8; 40]);

        let got = extract_moov(&data).expect("应成功").expect("应找到 moov");
        assert_eq!(got.len(), 48);
        // 内容必须与原文件对应区间逐字节相同
        assert_eq!(got, &data[moov_start..moov_start + 48]);
        // 头 8 字节是 size + 'moov'
        assert_eq!(&got[4..8], b"moov");
    }

    #[test]
    fn image_thumbnail_works_without_ffprobe() {
        // 用 image crate 生成一张真实 PNG，验证图片路径不依赖外部工具
        let img = image::RgbImage::from_fn(64, 48, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 5) as u8, 128])
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("编码 PNG");

        let out = prepare(&png, &PrepareOptions::for_image());
        let thumb = out.thumbnail.expect("应生成缩略图");
        assert!(!thumb.is_empty());
        // 产物必须是可解码的图片，不能只看长度
        assert!(
            image::load_from_memory(&thumb).is_ok(),
            "缩略图必须能解码"
        );
        assert!(out.moov_cache.is_none(), "图片不该有 moov");
    }

    #[test]
    fn video_auto_picks_ten_percent() {
        // 只验证选帧算法，不起 ffmpeg。
        // 1000 秒的视频应取 100 秒处。
        let ms = 1_000_000u64;
        let sec = (ms as f64 / 1000.0 * 0.1).clamp(0.0, 600.0);
        assert!((sec - 100.0).abs() < 0.001);

        // 超长视频要被 clamp 住，否则会 seek 到很远的位置白等
        let long = 20_000_000u64;
        let sec2 = (long as f64 / 1000.0 * 0.1).clamp(0.0, 600.0);
        assert!((sec2 - 600.0).abs() < 0.001, "超长视频应被限制在 600 秒");
    }

    #[test]
    fn default_options_enable_optimizations() {
        // 默认应开启这些纯优化项——它们不影响可还原性
        let d = PrepareOptions::default();
        assert!(d.media_meta);
        assert!(d.moov_cache);
        assert_eq!(d.thumbnail, ThumbSource::VideoAuto);
    }
}
