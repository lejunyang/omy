//! 把容器载荷展开到磁盘。
//!
//! # 为什么这一层在 core
//!
//! [`crate::pack`] 的模块文档写过同一件事：CLI 先实现了遍历逻辑，GUI 要做
//! 文件夹加密时面临「复制一份还是提上来」，复制的代价不是多写几行，而是
//! **两份实现迟早分歧**。
//!
//! 解包这边的分歧代价更高，因为它包含两类安全相关的判断：
//!
//! - **路径逃逸防护**（`..`、绝对路径、盘符）。复制一份意味着以后修补一个
//!   逃逸漏洞时，另一个入口仍然可被利用，而且没人会想起来它。
//! - **文件名兼容处理**（Windows 非法字符与保留名）。两份实现给出不同的
//!   替换结果，同一个容器在 CLI 和 GUI 解出来会得到不同的文件名。
//!
//! # 元数据还原为什么在这里面调用，而不是交给调用方
//!
//! [`crate::restore::restore_metadata`] 有一个顺序约束：必须在**全部条目
//! 落盘之后**才能调用（新建目录项会更新父目录的 mtime）。把它放在本函数
//! 内部的末尾，这个约束就由结构保证，任何调用方都不可能弄错；交给调用方
//! 则意味着每个入口都要记住这件事，而忘记的后果是「文件时间对了、目录
//! 时间还是现在」——只在非空目录上出现，很容易被当成偶发问题。

use crate::container::{ContainerIndex, EntryKind};
use crate::error::{Error, Result};
use crate::restore::RestoreReport;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// [`SkippedEntry::reason`]：内容没通过认证，或载荷缺了一段。
pub const DAMAGED: &str = "damaged";

/// 未能还原的条目及原因。
#[derive(Debug, Clone)]
pub struct SkippedEntry {
    /// 条目路径（相对容器根，用 `/` 连接）。
    pub path: String,
    /// 稳定代号，同时是 JSON 字段值与翻译键后缀。
    pub reason: &'static str,
}

/// 给一次还原里的每个条目找位置，保证它们不会互相覆盖。
///
/// 密文里两个不同的名字，到磁盘上可能是同一个：Windows 与 macOS 不分大小写，
/// `a?` 与 `a*` 在 Windows 上都会清理成 `a_`。直接写的话后一个静默盖掉前一个，
/// 报告里却算成功还原了两个文件。
#[derive(Debug, Default)]
pub(crate) struct Placer(HashSet<String>);

impl ExtractReport {
    /// 是否有文件因内容损坏而没能还原。
    #[must_use]
    pub fn has_damage(&self) -> bool {
        self.skipped.iter().any(|s| s.reason == DAMAGED)
    }
}

impl Placer {
    fn key(p: &Path) -> String {
        p.to_string_lossy().to_lowercase()
    }

    /// 记下一个目录。重名的目录合并即可，不需要改名。
    pub(crate) fn dir(&mut self, p: &Path) {
        self.0.insert(Self::key(p));
    }

    /// `p` 会盖掉本次已写出的内容时，换成 `名字 (2).后缀`。返回 (位置, 是否改了名)。
    ///
    /// 是否真的相撞由文件系统说了算：区分大小写的系统上 `A` 与 `a` 是两个文件，
    /// 都该保留原名。
    pub(crate) fn file(&mut self, p: PathBuf) -> (PathBuf, bool) {
        let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let mut at = p.clone();
        let mut n = 2u32;
        while self.0.contains(&Self::key(&at)) && at.symlink_metadata().is_ok() {
            at = p.with_file_name(format!("{stem} ({n}){ext}"));
            n = n.saturating_add(1);
        }
        self.0.insert(Self::key(&at));
        let renamed = at != p;
        (at, renamed)
    }
}

/// 解包结果。
#[derive(Debug)]
pub struct ExtractReport {
    /// 容器根目录在磁盘上的实际位置。
    pub root: PathBuf,
    /// 写出的文件数。
    pub files: usize,
    /// 创建的目录数。
    pub dirs: usize,
    /// 成功创建的符号链接数。
    pub links: usize,
    /// 因平台限制被改名的条目（原路径）。
    ///
    /// 必须报告：文件名被悄悄改掉的话，用户按原名找不到文件，
    /// 只会以为解包漏了东西（决策 N3，文档 05 §4.3）。
    pub adjusted: Vec<String>,
    /// 未能还原的条目。
    pub skipped: Vec<SkippedEntry>,
    /// 元数据还原报告。
    pub metadata: RestoreReport,
}

/// 把容器载荷展开到 `target` 目录下。
///
/// 会在 `target` 里建一层以容器根名命名的目录，条目落在其中——与 CLI
/// 既有行为一致。容器根名来自索引，不是密文文件名。
///
/// 那层目录若已存在，同名文件会被替换。要不要允许由调用方先用
/// [`container_root`] 检查：是否覆盖是用户的决定，core 替不了他。
///
/// # Errors
///
/// 目录创建失败、写盘失败、路径逃逸或载荷区间越界时返回错误。
///
/// 单个条目的问题**不算错误**，记进 `skipped` 继续：为一个链接、一个坏文件
/// 让其余内容都拿不出来，代价与收益不成比例。内容损坏的记为 [`DAMAGED`]，
/// 调用方应当检查 [`ExtractReport::has_damage`] 并如实告诉用户没有完整还原。
pub fn extract_container(
    idx: &ContainerIndex,
    payload: &[u8],
    target: &Path,
) -> Result<ExtractReport> {
    extract_container_with(
        idx,
        &mut |off, len| {
            let start = usize::try_from(off).unwrap_or(usize::MAX);
            let end = start.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
            // 归到 MalformedHeader 而不是载荷类错误：容器索引在头部
            // TLV 里，「区间超出载荷」说明索引本身不对
            payload.get(start..end).map(<[u8]>::to_vec).ok_or(Error::MalformedHeader {
                reason: "container entry payload range out of bounds",
            })
        },
        target,
    )
}

/// 每次从载荷里取多少明文。足够大以摊薄解密开销，又小到与文件大小无关。
pub const STREAM_WINDOW: u64 = 4 * 1024 * 1024;

/// 与 [`extract_container`] 相同，但按需读取载荷区间，而不是要求整份明文在内存里。
///
/// `read(offset, len)` 返回容器明文载荷中 `[offset, offset + len)` 的字节，
/// 调用方通常用 [`crate::source::read_source_range`] 直接从密文按块解密。
/// 每个条目按 [`STREAM_WINDOW`] 分段写盘，内存占用与容器大小无关——原来
/// 要先把整个容器解密进内存，几十 GB 的文件夹在手机上根本还原不了。
///
/// # Errors
///
/// 与 [`extract_container`] 一致；`read` 的错误原样返回。
pub fn extract_container_with(
    idx: &ContainerIndex,
    read: &mut dyn FnMut(u64, u64) -> Result<Vec<u8>>,
    target: &Path,
) -> Result<ExtractReport> {
    let root = container_root(idx, target);
    if root.is_dir() {
        // 上次还原到一半被强行结束，临时文件里是明文
        crate::fsatomic::cleanup_stale(&root);
    }
    std::fs::create_dir_all(&root).map_err(Error::Io)?;
    let mut placer = Placer::default();
    let mut placed: Vec<(PathBuf, &crate::container::ContainerEntry)> = Vec::new();

    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut links = 0usize;
    // 平台不允许建链接的条目数。累计计数而不是逐条记录：报告要说
    // 「3 个链接因平台限制未还原」，不是重复三行同样的话。
    let mut unsupported_links = 0usize;
    // 建链接时的真实失败（区别于平台不支持），带路径和原因。
    let mut link_failures: Vec<(String, String)> = Vec::new();
    let mut adjusted: Vec<String> = Vec::new();
    let mut skipped: Vec<SkippedEntry> = Vec::new();
    let link_map = LinkMap::new(idx);

    // 先建所有目录，含空目录——空目录必须显式还原，否则会丢失
    // （文档 05 §2.2 为此在索引里显式记录 dir 条目）
    for e in &idx.entries {
        if e.kind == EntryKind::Dir {
            let (p, was_adjusted) = safe_join(&root, &e.path)?;
            if was_adjusted {
                adjusted.push(e.display_path());
            }
            if p.is_dir() {
                crate::fsatomic::cleanup_stale(&p);
            }
            std::fs::create_dir_all(&p).map_err(Error::Io)?;
            dirs = dirs.saturating_add(1);
            placer.dir(&p);
            placed.push((p, e));
        }
    }

    for e in &idx.entries {
        match e.kind {
            EntryKind::File => {
                let (p, was_adjusted) = safe_join(&root, &e.path)?;
                let (p, renamed) = placer.file(p);
                if was_adjusted || renamed {
                    adjusted.push(e.display_path());
                }
                if let Some(parent) = p.parent() {
                    // 父目录可能因为改名而与上面建的那个不同名，补一次
                    std::fs::create_dir_all(parent).ok();
                }
                if write_entry(&p, e.offset, e.size, e.hash.as_ref(), read)? {
                    files = files.saturating_add(1);
                    placed.push((p, e));
                } else {
                    skipped.push(SkippedEntry { path: e.display_path(), reason: DAMAGED });
                }
            }
            EntryKind::Symlink | EntryKind::Dir => {}
        }
    }

    // 链接单独走一遍，必须在所有文件和目录都落盘之后。
    //
    // 原因是目标类型：Windows 分 symlink_file 与 symlink_dir 两个不同的
    // 系统调用，选错会建出类型不符的链接。判断依据是目标当前是不是目录，
    // 而容器内的链接完全可能指向索引里排在它后面的条目——放在同一个循环里
    // 就会在目标还没落盘时去判断，把指向目录的链接建成文件型。
    //
    // 顺带也让「链接指向同容器内的文件」这种常见情况不再是悬空链接。
    for e in &idx.entries {
        if e.kind != EntryKind::Symlink {
            continue;
        }
        let (p, was_adjusted) = safe_join(&root, &e.path)?;
        if was_adjusted {
            adjusted.push(e.display_path());
        }
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).ok();
        }

        // 目标缺失的链接条目在 container 层就被拒了（见
        // `symlink_without_target_rejected`），这里再兜一次：
        // 拿不到目标就没法建，如实报告而不是建一个空链接。
        let Some(target) = &e.target else {
            skipped.push(SkippedEntry {
                path: e.display_path(),
                reason: "symlink_no_target",
            });
            continue;
        };

        // 指向容器之外的链接不还原。
        //
        // 这是一个真实的逃逸口：`safe_join` 只管住了链接**自身**要落在哪，
        // 完全没看它**指向**哪。一个恶意容器可以放 `link -> C:\Windows` 或
        // `link -> ../../../etc/passwd`，解开后用户在文件管理器里点进去，
        // 就在容器外面操作了——而他以为自己还在解出来的目录里。
        //
        // 拒绝而不是改写成安全路径：改写会得到一个指向别处的链接，看着正常
        // 却指错地方，比不建更难发现。如实报告，让用户知道容器里有这么一项。
        if !link_target_stays_inside(&root, &p, target) || !link_map.stays_inside(&e.path, target) {
            skipped.push(SkippedEntry {
                path: e.display_path(),
                reason: "symlink_escapes_root",
            });
            continue;
        }

        match create_symlink(target, &p) {
            Ok(()) => links = links.saturating_add(1),
            Err(err) if is_privilege_error(&err) => {
                // 平台不允许建链接（Windows 未开开发者模式时必然如此）。
                // 归 unsupported 而不是 failure：目标仍在加密文件里，换
                // 环境能还原，报成失败会让人反复重试一件不可能成功的事。
                unsupported_links = unsupported_links.saturating_add(1);
            }
            Err(err) => {
                // 其他失败是这次操作的问题（同名文件已占位、磁盘问题），
                // 重试可能就好了，要如实报错。
                link_failures.push((e.display_path(), err.to_string()));
            }
        }
    }

    // 必须在这里——所有条目都已落盘。见模块文档
    let mut metadata = crate::restore::restore_metadata_at(placed.into_iter());

    // 链接的结果并进同一份报告，而不是在 ExtractReport 上另开两个字段：
    // 对用户来说「链接没能还原」和「权限位没能还原」是同一类信息——这次
    // 拿不到但值还在加密文件里，展示与翻译都该走同一条路径。
    metadata.note_unsupported_n(
        crate::restore::UnsupportedKind::Symlink,
        unsupported_links,
    );
    for (path, reason) in link_failures {
        metadata.push_failure(path, "symlink", reason);
    }

    Ok(ExtractReport {
        root,
        files,
        dirs,
        links,
        adjusted,
        skipped,
        metadata,
    })
}

/// 容器会解开到 `target` 下的哪个目录。
#[must_use]
pub fn container_root(idx: &ContainerIndex, target: &Path) -> PathBuf {
    target.join(sanitize_filename(&idx.root))
}

/// 把一个容器条目分段写到 `path`，边写边算哈希。
///
/// 逐文件哈希校验：容器里某个文件坏了要能精确指出是哪个。整体 AEAD 已经
/// 保证了完整性，但它只能说「这个容器坏了」。流式写入时哈希要到最后才知道，
/// 所以先写临时文件，对上了才换到目标位置：直接写目标的话，中途失败时用户
/// 原来那份同名文件已经被截断，再删掉半成品就什么都不剩了。
///
/// 返回 `false` 表示这个条目的内容坏了、没有写出任何东西。写盘失败、索引本身
/// 不合法才是错误——那些继续下去也没有意义。
fn write_entry(
    path: &Path,
    offset: u64,
    size: u64,
    expect: Option<&[u8; 32]>,
    read: &mut dyn FnMut(u64, u64) -> Result<Vec<u8>>,
) -> Result<bool> {
    use blake2::digest::{Digest, consts::U32};

    let mut out = crate::fsatomic::AtomicWriter::create(path)?;
    let mut hasher = blake2::Blake2b::<U32>::new();
    let mut done = 0u64;
    while done < size {
        let n = size.saturating_sub(done).min(STREAM_WINDOW);
        let bytes = match read(offset.saturating_add(done), n) {
            Ok(b) => b,
            Err(e @ Error::MalformedHeader { .. }) => return Err(e),
            Err(_) => return Ok(false),
        };
        if bytes.len() as u64 != n {
            return Err(Error::MalformedHeader {
                reason: "container entry payload range out of bounds",
            });
        }
        hasher.update(&bytes);
        out.write_all(&bytes)?;
        done = done.saturating_add(n);
    }
    if let Some(expect) = expect {
        let actual: [u8; 32] = hasher.finalize().into();
        if &actual != expect {
            return Ok(false);
        }
    }
    out.commit_restored()?;
    Ok(true)
}

/// 创建一个符号链接，`target` 是链接内容，`link` 是要创建的路径。
///
/// # 为什么 Windows 要分两个调用
///
/// Windows 的 `CreateSymbolicLinkW` 要在创建时就声明目标是文件还是目录
/// （Unix 只有一个 `symlink`，不关心目标类型）。声明错了会得到一个类型
/// 不符的链接：资源管理器里点开报错，`std::fs::metadata` 跟随后也拿不到
/// 正确的类型——是个能建成功但不可用的产物，比直接失败更难查。
///
/// 判断依据是**目标当前是不是目录**。目标不存在（悬空链接）时只能猜，
/// 这里按文件处理：文件型是更常见的情况，而且猜错的代价对悬空链接来说
/// 暂时不显现（等目标出现后才可能暴露）。
///
/// # 实测结论（开发者模式下）
///
/// 这段判断**不是**多余的保险，类型选错的后果已经实测过：把两个调用对调
/// 之后，链接照样建得出来（`is_symlink` 仍为 true），但 `metadata` 跟随
/// 时 `dlink` 报 permission denied、`flink` 报 not a directory，读文件
/// 直接「拒绝访问」——正是那种「能创建但不可用」的产物。
///
/// 另一个实测得到的细节：Windows 沿链接**路径**穿越时并不校验这个类型
/// 标记，所以即便类型选错，「透过 dlink 读 sub/inside.txt」照样成功。
/// 判断链接是否健康只能对链接自身取 `metadata`，不能靠能不能穿过去读文件
/// （`link_to_dir_inside_container_gets_right_type` 的注释里记了这一点，
/// 因为拿后者当判据的测试是抓不到缺陷的）。
///
/// 悬空链接在有特权时也能正常创建，所以不需要为它推迟或跳过。
///
/// # 分隔符必须换成反斜杠
///
/// 容器里的路径一律用 `/` 分隔（跨平台的容器格式只能这样），但 Windows
/// **不接受目标里的正斜杠**。这个错误的形态很坏：链接照样**创建成功**，
/// `is_symlink` 为 true、`read_link` 也读得回来，只有跟随时才报
/// `winerror 123`（`InvalidFilename`）。也就是说不转换的话，`links` 会
/// 报成功，磁盘上却是一个点开就报错的坏链接。
///
/// 受影响的是任何目标带子目录的链接（`../lib/libfoo.so` 这类很常见），
/// 尤其是在 Unix 上打包、拿到 Windows 解开的容器。
#[cfg(windows)]
fn create_symlink(target: &str, link: &Path) -> std::io::Result<()> {
    // 见上：正斜杠会让链接建得出来却跟随不了
    let target = target.replace('/', "\\");

    // 相对目标要相对链接所在目录解析，不是相对进程当前目录——
    // 用当前目录判断会在链接不在 cwd 下时得到错误的类型判断。
    let base = link.parent().unwrap_or(Path::new("."));
    let resolved = base.join(&target);

    if resolved.is_dir() {
        std::os::windows::fs::symlink_dir(&target, link)
    } else {
        std::os::windows::fs::symlink_file(&target, link)
    }
}

#[cfg(unix)]
fn create_symlink(target: &str, link: &Path) -> std::io::Result<()> {
    // Unix 不区分目标类型，一个调用搞定
    std::os::unix::fs::symlink(target, link)
}

/// 名字在磁盘上的比较形式：先经 [`sanitize_filename`]，再在大小写不敏感的
/// 平台上折叠。
fn on_disk_key(name: &str) -> String {
    let s = sanitize_filename(name);
    if cfg!(any(windows, target_os = "macos")) { s.to_lowercase() } else { s }
}

/// 容器里全部符号链接，用来按「系统实际会怎么走」推演一条链接。
///
/// # 为什么只看单条链接的字面路径不够
///
/// [`link_target_stays_inside`] 逐条看都在容器内的链接，串起来可以走出去：
///
/// ```text
/// a/b/up  -> ../..            （容器根，合法）
/// out     -> a/b/up/../secret （字面上是 a/b/secret，合法）
/// ```
///
/// 系统解析 `out` 时先跟随 `up` 回到根，再执行 `..`，就到了容器外面。
/// 所以这里带着「哪些路径是链接」的知识，逐个组件地走一遍。
struct LinkMap<'a>(HashMap<Vec<String>, &'a str>);

impl<'a> LinkMap<'a> {
    fn new(idx: &'a ContainerIndex) -> Self {
        let mut map = HashMap::new();
        for e in idx.entries.iter().filter(|e| e.kind == EntryKind::Symlink) {
            if let Some(t) = &e.target {
                // 同一位置先出现的先建出来，后一条会因「已存在」而失败
                map.entry(e.path.iter().map(|c| on_disk_key(c)).collect::<Vec<_>>())
                    .or_insert(t.as_str());
            }
        }
        Self(map)
    }

    /// 从 `link` 所在目录出发走 `target`，全程不离开容器根。
    fn stays_inside(&self, link: &[String], target: &str) -> bool {
        // 与系统的 ELOOP 上限同一个量级，兼防循环链接
        let mut budget = 40u32;
        let mut at: Vec<String> = Vec::new();
        let parent: PathBuf = link.iter().take(link.len().saturating_sub(1)).collect();
        self.walk(&mut at, &parent, &mut budget) && self.walk(&mut at, Path::new(target), &mut budget)
    }

    fn walk(&self, at: &mut Vec<String>, path: &Path, budget: &mut u32) -> bool {
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if at.pop().is_none() {
                        return false;
                    }
                }
                Component::Normal(name) => {
                    at.push(on_disk_key(&name.to_string_lossy()));
                    if let Some(next) = self.0.get(at.as_slice()) {
                        let Some(left) = budget.checked_sub(1) else { return false };
                        *budget = left;
                        at.pop();
                        if !self.walk(at, Path::new(next), budget) {
                            return false;
                        }
                    }
                }
                Component::Prefix(_) | Component::RootDir => return false,
            }
        }
        true
    }
}

/// 单条链接的字面目标是否仍落在 `root` 内。多条串起来的情况见 [`LinkMap`]。
///
/// `link` 是链接自身的落盘路径，`target` 是要写进链接的内容。
///
/// # 为什么不用 `canonicalize`
///
/// 目标此刻可能还不存在（悬空链接是合法的），`canonicalize` 会直接报错，
/// 于是所有悬空链接都会被误判成逃逸。这里改用纯路径推演：不碰文件系统，
/// 只按组件消解 `.` 与 `..`。
///
/// 顺带的好处是不受符号链接自身影响——`canonicalize` 会跟随路径上已存在的
/// 链接，攻击者可以借此让「检查时」和「使用时」看到不同的结果。
fn link_target_stays_inside(root: &Path, link: &Path, target: &str) -> bool {
    let t = Path::new(target);

    // 绝对路径（含 Windows 的盘符与 UNC）一律拒绝。就算它字面上落在 root
    // 里，也是一条写死了本机位置的链接：换台机器解开必然指向不存在的地方，
    // 还把原机器的目录结构泄进了容器
    if t.is_absolute() || t.has_root() {
        return false;
    }

    // 相对目标以链接**所在目录**为基准解析，不是以进程当前目录
    let Some(base) = link.parent() else {
        return false;
    };

    // 按组件消解。用 `pop` 处理 `..` 而不是留给系统：留着 `..` 的话
    // `starts_with` 会把 `root/a/../../x` 判成在 root 内
    let mut acc = base.to_path_buf();
    for comp in t.components() {
        match comp {
            std::path::Component::ParentDir => {
                // 已经退到 root 就不能再退。这里必须先判断再 pop：
                // pop 到 root 之上再比较就已经晚了
                if acc == root {
                    return false;
                }
                if !acc.pop() {
                    return false;
                }
            }
            std::path::Component::CurDir => {}
            // 绝对路径成分在上面已经挡掉，剩下的只可能是普通名字
            other => acc.push(other.as_os_str()),
        }
    }

    acc.starts_with(root)
}

/// 这个错误是不是「平台/权限不允许建符号链接」。
///
/// 决定报 unsupported 还是 failure，两者对用户的含义完全不同（见
/// [`crate::restore::RestoreReport`] 的文档）。
///
/// Windows 上不能只看 [`std::io::ErrorKind`]：无特权时返回的是
/// `ERROR_PRIVILEGE_NOT_HELD`（1314），而它并**不**映射成
/// `ErrorKind::PermissionDenied`，只看 kind 会把这个必然失败的情况
/// 报成普通失败，用户于是反复重试。实测本机（未开发者模式、未提权）
/// 建任何链接都得到这个错误。
#[cfg(windows)]
fn is_privilege_error(e: &std::io::Error) -> bool {
    /// `ERROR_PRIVILEGE_NOT_HELD`：调用方没有 `SeCreateSymbolicLinkPrivilege`。
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

    e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
        || e.kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(not(windows))]
fn is_privilege_error(e: &std::io::Error) -> bool {
    // Unix 上建链接不需要特权，权限不足是真的目录权限问题。
    // 仍归 unsupported：换个可写位置就能还原，和 Windows 一致。
    e.kind() == std::io::ErrorKind::PermissionDenied
}

/// 安全拼接路径，拒绝任何逃出 `root` 的结果，并报告是否改过名。
///
/// # Errors
///
/// 路径组件非法或拼接结果逃出 `root` 时返回错误。
///
/// # 为什么校验两遍
///
/// `ContainerIndex::parse` 已经校验过组件，这里再查一次是纵深防御：
/// 解析与落盘之间隔着好几层调用，将来任何一处改动引入回归，都会在
/// 真正写盘之前被这一道拦住。
pub fn safe_join(root: &Path, comps: &[String]) -> Result<(PathBuf, bool)> {
    let mut p = root.to_path_buf();
    let mut adjusted = false;
    for c in comps {
        crate::container::validate_component(c)?;
        let s = sanitize_filename(c);
        if s != *c {
            adjusted = true;
        }
        p.push(s);
    }
    if !p.starts_with(root) {
        return Err(Error::MalformedHeader {
            reason: "container entry path escapes target directory",
        });
    }
    Ok((p, adjusted))
}

/// 把文件名调整为当前平台可用形式。
///
/// 名字来自密文内部，是不可信输入。结果保证是**单个**路径组件，且不是 `.` 或
/// `..`——调用方会直接拿它拼到目标目录后面，放过 `..` 就等于让发文件的人决定
/// 往哪写。
///
/// Windows 禁止 `\ / : * ? " < > |`、控制字符，以及一批设备保留名。
/// **绝不静默丢弃**：调用方会把改过名的项报告给用户（决策 N3）。
#[must_use]
pub fn sanitize_filename(name: &str) -> String {
    #[cfg(windows)]
    {
        const BAD: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        const RESERVED: &[&str] = &[
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
            "LPT9",
        ];
        let mut s: String = name
            .chars()
            .map(|c| {
                if BAD.contains(&c) || (c as u32) < 0x20 {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        // 结尾的点与空格在 Windows 上会被吞掉，留着会导致
        // 「写进去的名字和读出来的不一样」
        while s.ends_with('.') || s.ends_with(' ') {
            s.pop();
        }
        let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            s = format!("_{s}");
        }
        if s.is_empty() {
            s = String::from("_");
        }
        s
    }
    #[cfg(not(windows))]
    {
        // Unix 只需处理 / 与 NUL
        let s: String = name
            .chars()
            .map(|c| if c == '/' || c == '\0' { '_' } else { c })
            .collect();
        match s.as_str() {
            "" | "." => String::from("_"),
            ".." => String::from("__"),
            _ => s,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{ContainerBuilder, EntryMeta};

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("omy-unpack-{tag}"));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn extracts_files_dirs_and_empty_dirs() {
        let root = tmp("basic");
        let mut b = ContainerBuilder::new("myfolder");
        b.add_dir(vec!["sub".into()], EntryMeta::default()).unwrap();
        b.add_dir(vec!["empty".into()], EntryMeta::default())
            .unwrap();
        b.add_file(vec!["a.txt".into()], 3, None, EntryMeta::default())
            .unwrap();
        b.add_file(
            vec!["sub".into(), "b.txt".into()],
            4,
            None,
            EntryMeta::default(),
        )
        .unwrap();
        let idx = b.finish().unwrap();

        let rep = extract_container(&idx, b"aaabbbb", &root).unwrap();
        assert_eq!(rep.files, 2);
        assert_eq!(rep.dirs, 2);
        assert!(rep.root.ends_with("myfolder"), "根名取自索引");
        assert_eq!(
            std::fs::read(rep.root.join("a.txt")).unwrap(),
            b"aaa",
            "区间必须对上：错了会解出别的文件的内容"
        );
        assert_eq!(std::fs::read(rep.root.join("sub/b.txt")).unwrap(), b"bbbb");
        // 空目录必须还原。不显式建的话它会静默消失，
        // 而用户是有意留着它的
        assert!(rep.root.join("empty").is_dir(), "空目录必须还原");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn metadata_is_restored_without_caller_doing_anything() {
        // 顺序约束由结构保证：调用方不需要（也不能）自己记得在落盘之后
        // 再调 restore_metadata。这条锁住「解包即还原元数据」。
        let root = tmp("meta");
        const T: i128 = 1_551_968_736_000_000_000;
        let mut b = ContainerBuilder::new("f");
        b.add_dir(vec!["sub".into()], EntryMeta {
            mtime_ns: Some(T),
            ..EntryMeta::default()
        })
        .unwrap();
        b.add_file(vec!["sub".into(), "a.txt".into()], 1, None, EntryMeta {
            mtime_ns: Some(T),
            ..EntryMeta::default()
        })
        .unwrap();
        let idx = b.finish().unwrap();

        let rep = extract_container(&idx, b"x", &root).unwrap();
        assert_eq!(rep.metadata.mtime_restored, 2, "文件和目录都该设上");

        // 查磁盘上的真实值，不只看计数——计数是自己报的
        for rel in ["sub", "sub/a.txt"] {
            let got = std::fs::metadata(rep.root.join(rel))
                .unwrap()
                .modified()
                .unwrap();
            let want = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(T as u64);
            let d = got
                .duration_since(want)
                .unwrap_or_else(|e| e.duration())
                .as_secs();
            assert!(d < 2, "{rel} 的 mtime 应当已还原，实际 {got:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hash_mismatch_is_caught_per_file() {
        // 整体 AEAD 只能说「这个容器坏了」，逐文件哈希才能指出是哪个。
        // 不校验的话坏内容会静默落盘
        let root = tmp("hash");
        let mut b = ContainerBuilder::new("f");
        b.add_file(vec!["a.txt".into()], 3, Some([0u8; 32]), EntryMeta::default())
            .unwrap();
        let idx = b.finish().unwrap();
        let rep = extract_container(&idx, b"aaa", &root).unwrap();
        assert!(rep.has_damage(), "哈希不匹配必须报告，不能静默写出坏内容");
        assert_eq!((rep.files, rep.skipped[0].path.as_str()), (0, "a.txt"), "要指出是哪个");
        assert!(!rep.root.join("a.txt").exists(), "坏内容不能落盘");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn payload_range_out_of_bounds_is_rejected() {
        // 索引声称的区间超出实际载荷。不检查就是越界读
        let root = tmp("oob");
        let mut b = ContainerBuilder::new("f");
        b.add_file(vec!["a.txt".into()], 999, None, EntryMeta::default())
            .unwrap();
        let idx = b.finish().unwrap();
        assert!(extract_container(&idx, b"aaa", &root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlinks_are_restored_or_reported_never_silently_dropped() {
        // 这条测试在两种环境下都必须有意义，所以按实际能力分支断言：
        // 能建链接（Unix，或开了开发者模式的 Windows）就要求真的建出来；
        // 不能建（本机实测：未提权的 Windows 必然失败）就要求归到
        // unsupported 而不是 failures。
        //
        // 无论哪种，都不允许「既没建出来又没报告」——那会让用户以为容器
        // 里本来就没有这个链接。
        let root = tmp("symlink");
        let mut b = ContainerBuilder::new("f");
        b.add_file(vec!["target.txt".into()], 3, None, EntryMeta::default())
            .unwrap();
        b.add_symlink(
            vec!["link".into()],
            "target.txt".into(),
            EntryMeta::default(),
        )
        .unwrap();
        let idx = b.finish().unwrap();

        let rep = extract_container(&idx, b"abc", &root).unwrap();
        let link = rep.root.join("link");

        let unsupported_links = rep
            .metadata
            .unsupported
            .iter()
            .find(|(k, _)| *k == crate::restore::UnsupportedKind::Symlink)
            .map(|(_, n)| *n)
            .unwrap_or(0);

        if rep.links == 1 {
            // 建成功了：查磁盘上的真实类型，不只看计数——计数是自己报的。
            // 用 symlink_metadata，metadata 会跟随链接看到目标的类型
            let md = std::fs::symlink_metadata(&link).expect("链接该在磁盘上");
            assert!(
                md.file_type().is_symlink(),
                "报告说建了链接，磁盘上却不是链接"
            );
            assert_eq!(
                std::fs::read_link(&link).unwrap().to_string_lossy(),
                "target.txt",
                "目标要和存进去的一致，指错地方等于没还原"
            );
            assert_eq!(unsupported_links, 0, "建成功了就不该报不支持");
            assert!(rep.metadata.failures.is_empty(), "建成功了不该有失败");
        } else {
            assert_eq!(rep.links, 0, "要么建成 1 个，要么 0 个");
            assert_eq!(
                unsupported_links, 1,
                "建不出来必须报成 unsupported（换环境能还原），\
                 而不是 failures（让人反复重试）或干脆不报；实际 {:?} / {:?}",
                rep.metadata.unsupported, rep.metadata.failures
            );
            assert!(
                rep.metadata.failures.is_empty(),
                "平台限制不该记进 failures，实际 {:?}",
                rep.metadata.failures
            );
        }

        // 不管链接建没建成，同容器里的普通文件都要正常落盘——
        // 链接失败不该拖累其他条目
        assert_eq!(rep.files, 1);
        assert_eq!(
            std::fs::read(rep.root.join("target.txt")).unwrap(),
            b"abc",
            "链接的成败不该影响文件内容"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn link_to_dir_inside_container_gets_right_type() {
        // 锁住两件事：链接类型选对了，以及「链接在所有文件目录落盘之后
        // 才创建」这个顺序约束。
        //
        // 索引里链接排在它的目标**之前**（add_symlink 先调用）。如果实现
        // 把链接和文件放在同一个循环里处理，创建链接时目标还不存在，
        // Windows 上 `is_dir()` 对不存在的路径返回 false，于是指向目录的
        // 链接被建成文件型——能建成功但不可用。
        //
        // # 判据为什么是「对链接自身取 metadata」
        //
        // 变异测试实测过（把 symlink_dir / symlink_file 对调）：
        //
        // - `metadata(dlink)` 报 permission denied、`metadata(flink)` 报
        //   not a directory——**能抓到**。
        // - 而「透过 dlink 读 sub/inside.txt」在变异后**照样成功**：Windows
        //   沿链接路径穿越时并不校验这个类型标记。拿它当判据等于没测。
        //
        // 所以查的是链接自身跟随后的类型，不是能不能穿过去读到文件。
        let root = tmp("linkorder");
        let mut b = ContainerBuilder::new("f");
        b.add_symlink(vec!["dlink".into()], "sub".into(), EntryMeta::default())
            .unwrap();
        b.add_symlink(
            vec!["flink".into()],
            "sub/inside.txt".into(),
            EntryMeta::default(),
        )
        .unwrap();
        b.add_dir(vec!["sub".into()], EntryMeta::default()).unwrap();
        b.add_file(
            vec!["sub".into(), "inside.txt".into()],
            2,
            None,
            EntryMeta::default(),
        )
        .unwrap();
        let idx = b.finish().unwrap();

        let rep = extract_container(&idx, b"hi", &root).unwrap();

        // 建不出链接的环境（未开开发者模式的 Windows）跳过后半段——那里由
        // symlinks_are_restored_or_reported_never_silently_dropped 覆盖，
        // 本条测的是「建出来之后类型对不对」
        if rep.links == 0 {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        assert_eq!(rep.links, 2, "两个链接都该建出来");

        // 目录链接跟随后必须是目录。类型选错时这里直接报错而不是返回 false
        let dmd = std::fs::metadata(rep.root.join("dlink"))
            .expect("目录链接跟随失败，说明类型选错了");
        assert!(dmd.is_dir(), "dlink 跟随后该是目录");

        // 文件链接跟随后必须是文件，且内容读得出来
        let fmd = std::fs::metadata(rep.root.join("flink"))
            .expect("文件链接跟随失败，说明类型选错了");
        assert!(fmd.is_file(), "flink 跟随后该是文件");
        assert_eq!(
            std::fs::read(rep.root.join("flink")).expect("读文件链接失败"),
            b"hi",
            "透过文件链接该读到目标内容"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlink_entry_without_target_is_reported() {
        // 正常路径下 container 层就拒了没目标的链接条目，所以这里要手工
        // 构造。仍要测：损坏或手工拼的容器不该让我们建出一个空链接，
        // 也不该静默忽略
        let root = tmp("notarget");
        let mut b = ContainerBuilder::new("f");
        b.add_symlink(vec!["link".into()], "t".into(), EntryMeta::default())
            .unwrap();
        let mut idx = b.finish().unwrap();
        // 绕过 builder 校验，模拟坏容器
        for e in &mut idx.entries {
            if e.kind == EntryKind::Symlink {
                e.target = None;
            }
        }

        let rep = extract_container(&idx, b"", &root).unwrap();
        assert_eq!(rep.links, 0, "没目标建不出链接");
        assert!(
            rep.skipped.iter().any(|s| s.reason == "symlink_no_target"),
            "必须如实报告，实际 {:?}",
            rep.skipped
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn link_targets_pointing_outside_are_refused() {
        // 纯函数级别地把逃逸判断的边界钉死。`safe_join` 只管链接自身落在
        // 哪，管不到它指向哪，所以这道检查是唯一的防线。
        let root = Path::new("/vault/root");
        let link = root.join("sub").join("l");

        // 该放行的：容器内的相对目标
        for ok in ["a.txt", "./a.txt", "d/e.txt", "../sibling.txt", "../a/../b"] {
            assert!(
                link_target_stays_inside(root, &link, ok),
                "{ok} 落在容器内，该放行"
            );
        }

        // 该拒绝的：爬出去、绝对路径、盘符、UNC
        for bad in [
            "../../outside.txt",
            "../../../../../../etc/passwd",
            // 先进子目录再爬出去，抵消掉的层数刚好越界。
            // 只做字符串前缀匹配的实现会漏掉这个
            "d/../../../outside.txt",
        ] {
            assert!(
                !link_target_stays_inside(root, &link, bad),
                "{bad} 爬出了容器，必须拒绝"
            );
        }

        // 绝对路径一律拒绝，即便字面上指回容器内——它写死了本机位置
        for abs in ["/etc/passwd", "/vault/root/a.txt"] {
            assert!(
                !link_target_stays_inside(root, &link, abs),
                "{abs} 是绝对路径，必须拒绝"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_absolute_link_targets_are_refused() {
        // Windows 特有的几种绝对形式。`Path::is_absolute` 对 `\foo` 这种
        // 「有根但无盘符」的路径返回 false，所以实现里还查了 has_root——
        // 漏掉它就会放行一条指向当前盘根目录的链接
        let root = Path::new(r"C:\vault\root");
        let link = root.join("l");
        for bad in [
            r"C:\Windows\System32",
            r"\\server\share\x",
            r"\Windows",
            r"C:\vault\root\a.txt",
        ] {
            assert!(
                !link_target_stays_inside(root, &link, bad),
                "{bad} 必须拒绝"
            );
        }
    }

    #[test]
    fn escaping_link_is_reported_not_created() {
        // 端到端确认：恶意容器里指向外面的链接不落盘，且如实报告。
        // 静默忽略会让用户以为容器里本来就没这项
        let root = tmp("escape");
        let mut b = ContainerBuilder::new("f");
        b.add_symlink(
            vec!["evil".into()],
            "../../../../outside.txt".into(),
            EntryMeta::default(),
        )
        .unwrap();
        let idx = b.finish().unwrap();

        let rep = extract_container(&idx, b"", &root).unwrap();
        assert_eq!(rep.links, 0, "逃逸的链接不该被创建");
        assert!(
            rep.skipped
                .iter()
                .any(|s| s.reason == "symlink_escapes_root"),
            "必须如实报告，实际 {:?}",
            rep.skipped
        );
        assert!(
            !rep.root.join("evil").exists(),
            "磁盘上不该出现这个链接"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_keeps_normal_names() {
        assert_eq!(sanitize_filename("report.docx"), "report.docx");
        assert_eq!(sanitize_filename("中文文件名.txt"), "中文文件名.txt");
    }

    #[cfg(windows)]
    #[test]
    fn sanitize_handles_windows_restrictions() {
        assert_eq!(sanitize_filename("report:2026?.txt"), "report_2026_.txt");
        assert_eq!(sanitize_filename("a<b>c"), "a_b_c");
        assert_eq!(sanitize_filename("trailing."), "trailing");
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_filename(""), "_");
    }

    #[test]
    fn failed_extract_keeps_the_file_already_there() {
        // 原地截断写入时，哈希对不上会先毁掉用户现有的同名文件，再把半成品
        // 删掉——旧内容和新内容都没了。
        let target = tmp("keep-existing");
        std::fs::create_dir_all(target.join("r")).unwrap();
        std::fs::write(target.join("r/a.txt"), b"mine").unwrap();
        let mut b = ContainerBuilder::new("r");
        b.add_file(vec!["a.txt".into()], 3, Some([9u8; 32]), EntryMeta::default()).unwrap();
        assert!(extract_container(&b.finish().unwrap(), b"bad", &target).unwrap().has_damage());
        assert_eq!(std::fs::read(target.join("r/a.txt")).unwrap(), b"mine");
        assert_eq!(std::fs::read_dir(target.join("r")).unwrap().count(), 1, "不能留下临时文件");
    }

    #[test]
    fn names_that_collide_on_disk_are_both_kept() {
        // Linux 上打包的 `Readme` 与 `README` 到 Windows、macOS 上是同一个文件。
        // 后写的盖掉先写的，报告却说还原了两个。
        let target = tmp("case");
        let mut b = ContainerBuilder::new("r");
        for name in ["Readme.txt", "README.TXT"] {
            b.add_file(vec![name.into()], 3, None, EntryMeta::default()).unwrap();
        }
        let rep = extract_container(&b.finish().unwrap(), b"onetwo", &target).unwrap();
        let mut got: Vec<_> = std::fs::read_dir(&rep.root)
            .unwrap()
            .flatten()
            .map(|e| std::fs::read(e.path()).unwrap())
            .collect();
        got.sort();
        assert_eq!(got, [b"one".to_vec(), b"two".to_vec()], "两份内容都必须在");
        let same_file = cfg!(any(windows, target_os = "macos"));
        assert_eq!(rep.adjusted.len(), usize::from(same_file), "改了名必须报告，没撞名不能乱改");

        // 再解一次到同一个地方是「替换」，不能因为文件已存在就越解越多
        extract_container(
            &{
                let mut b = ContainerBuilder::new("r");
                b.add_file(vec!["Readme.txt".into()], 3, None, EntryMeta::default()).unwrap();
                b.finish().unwrap()
            },
            b"new",
            &target,
        )
        .unwrap();
        assert_eq!(std::fs::read_dir(&rep.root).unwrap().count(), 2);
        assert_eq!(std::fs::read(rep.root.join("Readme.txt")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn restoring_a_link_does_not_open_up_its_target() {
        // 链接的权限位恒为 0777，而设置权限会跟随链接。照着设的话，私钥之类
        // 0600 的文件只因为有个链接指着它，就变成谁都能读写。
        use std::os::unix::fs::PermissionsExt as _;
        let target = tmp("link-mode");
        let mut b = ContainerBuilder::new("r");
        let mode = |m| EntryMeta { mode: Some(m), ..EntryMeta::default() };
        b.add_file(vec!["key".into()], 1, None, mode(0o600)).unwrap();
        b.add_symlink(vec!["link".into()], "key".into(), mode(0o777)).unwrap();
        let rep = extract_container(&b.finish().unwrap(), b"x", &target).unwrap();
        let got = std::fs::metadata(rep.root.join("key")).unwrap().permissions().mode();
        assert_eq!(got & 0o777, 0o600);
    }

    #[test]
    fn sanitized_name_is_always_one_harmless_component() {
        // 容器根名、树形目录名都来自密文。放过 `..` 或绝对路径，别人发来的
        // 一个加密包就能把文件写到用户选的目录之外。
        for evil in ["..", ".", "", "/etc", "../../x", "/", "a/../b"] {
            let s = sanitize_filename(evil);
            let comps: Vec<_> = Path::new(&s).components().collect();
            assert!(
                matches!(comps.as_slice(), [Component::Normal(_)]),
                "{evil:?} 清理后是 {s:?}，拼接后会离开目标目录"
            );
        }
    }

    #[test]
    fn container_root_name_cannot_leave_the_target() {
        let base = tmp("evil-root");
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let mut b = ContainerBuilder::new("..");
        b.add_file(vec!["evil.txt".into()], 4, None, EntryMeta::default()).unwrap();
        let rep = extract_container(&b.finish().unwrap(), b"evil", &target).unwrap();
        assert!(!base.join("evil.txt").exists(), "根名是 .. 时文件写到了目标目录外面");
        assert!(rep.root.starts_with(&target) && rep.root != target);
    }

    #[test]
    fn chained_links_cannot_walk_out() {
        // 每条单看都在容器内，跟着系统的解析顺序走就出去了。只逐条检查字面
        // 路径的话，用户点进 `out` 看到的是容器外面的文件。
        let link = |path: &str, target: &str| {
            crate::container::ContainerEntry::symlink(
                path.split('/').map(str::to_owned).collect(),
                target.to_owned(),
            )
        };
        let check = |entries: Vec<crate::container::ContainerEntry>, i: usize| {
            let idx = ContainerIndex { root: "r".into(), entries };
            let map = LinkMap::new(&idx);
            let e = &idx.entries[i];
            map.stays_inside(&e.path, e.target.as_deref().unwrap())
        };
        let up = || link("a/b/up", "../..");
        assert!(check(vec![up()], 0), "指回容器根本身是合法的");
        assert!(!check(vec![up(), link("out", "a/b/up/../secret")], 1), "目标里途经另一条链接");
        assert!(!check(vec![up(), link("a/b/up/y", "../../e")], 1), "链接自己落在另一条链接下面");
        assert!(!check(vec![link("x", "y"), link("y", "x")], 0), "循环链接不能死循环");
        assert!(check(vec![up(), link("ok", "a/b/file")], 1), "正常链接不能误伤");
        assert!(check(vec![link("lib/so", "so.1"), link("lib/so.1", "so.1.2")], 0), "常见的版本号链接链");
    }

    #[test]
    fn safe_join_rejects_traversal() {
        // 路径逃逸是本模块最重要的一道防线：容器索引来自文件，
        // 而文件内容是不可信输入
        let root = Path::new("/tmp/root");
        assert!(safe_join(root, &["..".to_string()]).is_err());
        assert!(safe_join(root, &["a".to_string(), "..".to_string()]).is_err());
        let (ok, adjusted) =
            safe_join(root, &["a".to_string(), "b.txt".to_string()]).unwrap();
        assert!(ok.starts_with(root));
        assert!(!adjusted, "正常名字不该被标记为已调整");
    }

    #[cfg(windows)]
    #[test]
    fn adjusted_names_are_reported() {
        // 名字被悄悄改掉的话，用户按原名找不到文件，只会以为解包漏了东西
        let root = tmp("adjust");
        let mut b = ContainerBuilder::new("f");
        // 问号在 Windows 上非法，但不像盘符——**不能**用 `a:b.txt` 试：
        // validate_component 会先把它按「路径组件形如盘符」拒掉（那道
        // 检查是对的，`C:` 这类组件在 Windows 上会被当成盘符，是真实的
        // 逃逸手段），于是根本走不到 sanitize_filename 这一步
        b.add_file(vec!["a?b.txt".into()], 1, None, EntryMeta::default())
            .unwrap();
        let idx = b.finish().unwrap();

        let rep = extract_container(&idx, b"x", &root).unwrap();
        assert_eq!(rep.adjusted, vec!["a?b.txt"], "改名必须报告");
        assert!(rep.root.join("a_b.txt").exists(), "落盘用的是调整后的名字");

        let _ = std::fs::remove_dir_all(&root);
    }
}
