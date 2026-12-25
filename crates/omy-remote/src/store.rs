//! [`RemoteStore`]：远程存储的统一契约。
//!
//! # 为什么是异步 trait，而 `BlockSource` 是同步的
//!
//! `omy_core::source::BlockSource` 刻意做成同步（见该模块文档）：它要被
//! 纯 CPU 的解密逻辑调用，异步化会污染整条调用链，还会给 `omy-core`
//! 强加一个 async 运行时依赖。
//!
//! 而 `RemoteStore` 是网络层，天然异步。两者的桥在 [`crate::source`]：
//! `RemoteSource` 在内部 `block_on`，把异步收敛在这一层，不外溢。

use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::{Capabilities, Result};

/// 从一个远程位置重新上传到另一个位置时，可保留的媒体语义。
///
/// 这是源驱动从真实远端元数据中解析出的提示，不由文件扩展名猜测。目标驱动若
/// 不支持对应语义可忽略它并按普通文件写入；`.omy` 与普通文档不会产生提示，
/// 因而始终保持逐字节的文件附件路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadMediaHint {
    /// Telegram 照片。重新发送时仍作为照片，服务端可能按照片规则再次压缩。
    Photo,
    /// Telegram 视频 document 的必要属性。
    Video {
        round_message: bool,
        supports_streaming: bool,
        nosound: bool,
        duration_millis: u64,
        width: i32,
        height: i32,
        mime_type: String,
    },
    /// Telegram 音频 document 的必要属性。
    Audio {
        voice: bool,
        duration_secs: u64,
        title: Option<String>,
        performer: Option<String>,
        waveform: Option<Vec<u8>>,
        mime_type: String,
    },
    /// Telegram GIF/动画 document。
    Animated { mime_type: String },
}

/// 远程位置里的一个条目。
///
/// 只有远程真实存在的元信息，不含任何需要解密才能得到的内容——
/// 真实文件名、缩略图那些要先读文件头再解，由上层完成。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// 在该位置内的标识。
    ///
    /// WebDAV 是路径，云盘 API 多是整数 ID。上层不解释它的含义，
    /// 只原样回传给驱动。
    pub id: String,
    /// 显示名（未解密的文件名，可能是密文名或伪装名）。
    pub name: String,
    /// 是否为目录。
    pub is_dir: bool,
    /// 字节数；目录为 `None`。
    pub size: Option<u64>,
    /// 服务端给出的修改时间（Unix 秒）。
    ///
    /// 用于判断缓存是否失效。**部分 WebDAV 服务端不提供**，此时为 `None`
    /// ——那种情况下缓存只能退化为短 TTL，不能假装能检测到变化。
    pub mtime: Option<i64>,
    /// 服务端给出的 ETag，用于缓存校验。同样可能缺失。
    pub etag: Option<String>,
    /// 服务端**随消息一起送来**的内嵌缩略图字节（完整可解码图片）。
    ///
    /// # 为什么放在 Entry 里
    ///
    /// 它是「列这个目录」的副产品：Telegram 的消息对象里本来就带着一份
    /// 几百字节的缩略图，取它**不需要任何额外请求**。放进 Entry 是为了让
    /// 「列目录顺便把缩略图也拿到」成为一次往返里的事——单独再设一个
    /// 「取缩略图」的接口，就变成每个文件多一次网络请求，而那正是这条
    /// 优化要避免的。
    ///
    /// # 这里必须是**可直接解码**的字节
    ///
    /// Telegram 的 stripped 缩略图在协议里是**去掉了标准量化表的残缺
    /// JPEG**，直接喂给 `<img>` 会得到一张永远加载失败、且不报任何错的图。
    /// 驱动层有责任在放进这个字段之前把它补成完整图片，
    /// 不能把「残缺字节」的处理责任推给上层——上层看不出区别。
    ///
    /// `None` 表示这个条目没有内嵌缩略图（普通文档、纯文本等），
    /// 那是正常情况，界面回退类型图标。
    pub thumb: Option<Vec<u8>>,
    /// 该条目所属的文件分栏短标识（仅 Telegram；其它 provider 为 `None`）。
    /// 取值 media/file/link/audio/gif，与 telegram store 的 `MediaTab::key`
    /// 一致。供「在文件中显示 / 定位到源文件」跳转时切到正确的分栏网格——
    /// 文件网格是按分栏过滤的，切错栏会看不到目标。
    pub media_tab: Option<&'static str>,
}

/// 目标名字已经被占用时怎么办。
///
/// 做成必填参数而不是默认覆盖：WebDAV 的 PUT 与 MOVE 天生会盖掉旧文件，
/// 哪个调用方忘了想这件事，用户的旧文件就没了，而且没有任何提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnExisting {
    /// 报 [`crate::Error::AlreadyExists`]，不动原来的文件。
    Refuse,
    /// 用户明确同意覆盖。只对文件生效，文件夹永远不会被一个文件替换掉。
    Replace,
}

/// 远程存储契约。
///
/// 实现者只需做字节搬运与目录列举；识别 omy 文件、解密、播放全部由
/// 上层复用 `omy-core` 完成。
#[allow(async_fn_in_trait)]
pub trait RemoteStore: Send + Sync {
    /// 该位置的能力**上界**。
    ///
    /// 必须如实声明。声明了做不到的能力，界面会把按钮点亮，用户点下去
    /// 才失败；漏声明能做到的，则是功能凭空消失。
    ///
    /// # 为什么是「上界」而不是「就是这样」
    ///
    /// 有些位置的能力**随目录而变**：「对话即目录」的模型下，同一个位置里
    /// 收藏夹可写、自己的频道可写、别人的公开频道只读、某些群禁止发文件。
    /// 位置级声明成可写，进只读频道后删除菜单照样是亮的、点了才报错；声明成
    /// 只读，则自己的频道也传不上去——两头都不对。
    ///
    /// 所以这里的语义是「这个位置**最多**能做什么」，而
    /// [`RemoteStore::effective_capabilities`] 给出「在这个目录里**实际**能做
    /// 什么」。**界面与命令层都要读后者**，前者只用于「这个位置整体值不值得
    /// 显示写入口」这类粗判断。
    fn capabilities(&self) -> Capabilities;

    /// 服务端要求暂停请求时，还要等多久；没有限制时为空。
    ///
    /// 限制期内读取会直接返回 [`crate::Error::RateLimited`]，不再碰网络：继续请求
    /// 只会让限制更久，对账号也有风险。长任务据此等到时间再接着做。
    fn cooldown(&self) -> Option<std::time::Duration> {
        None
    }

    /// 在某个目录下的**有效能力**。
    ///
    /// 默认等于位置级能力——这对目录间能力一致的位置（本地、WebDAV）是正确的，
    /// 所以它们不必实现这个方法。
    ///
    /// 能力随目录而变的驱动必须覆盖它，并且**只能收窄、不能放宽**：放宽意味着
    /// 位置级声明不再是上界，那么任何基于位置级做的粗判断（例如「整个位置只读，
    /// 不必显示上传按钮」）都会漏掉该目录，表现为「某个目录里明明能传，
    /// 入口却不出现」。
    ///
    /// 不支持目录权限探测的驱动只能按配置和真实授权 scope 收窄，并明确注明
    /// 资源权限仍由服务端执行时检查；调用方不能把这类结果说成“已验证目录可写”。
    ///
    /// # Errors
    ///
    /// 需要向服务端查询权限而查询失败时返回。此时调用方应当按**位置级能力
    /// 收窄后的保守值**处理，而不是假设可写——「没查到」不等于「有权限」。
    async fn effective_capabilities(&self, dir_id: &str) -> Result<Capabilities> {
        let _ = dir_id;
        Ok(self.capabilities())
    }

    /// 位置的可读描述，用于错误信息与日志。
    fn describe(&self) -> String;

    /// 远端缺少强版本时用会话世代隔离普通块缓存，不能把同长度当成未修改。
    fn cache_namespace(&self) -> String { String::new() }

    /// `id` 现在是哪个版本，本机缓存拿它区分新旧。内容换了它就要变。
    ///
    /// `None` 表示不知道，这时不能用以前存的文件头：换成同样大小的新文件后，
    /// 旧文件头会一直解出旧内容，而且怎么刷新都不变。默认是空串，给内容不会就地
    /// 改变的存储用（Telegram 改文件等于换一条消息）。
    ///
    /// 只看已经知道的，不发请求：列目录时每个文件都要问一次。
    fn content_version(&self, id: &str) -> Option<String> { let _ = id; Some(String::new()) }

    /// 按需补齐未知大小等元信息；默认驱动继续使用列目录得到的元信息。
    async fn stat(&self, id: &str) -> Result<Option<Entry>> { let _ = id; Ok(None) }

    /// 列出目录内容。`dir_id` 为空表示根。
    ///
    /// # Errors
    ///
    /// 网络失败、认证失败或目录不存在时返回。
    async fn list(&self, dir_id: &str) -> Result<Vec<Entry>>;

    /// 读取文件的 `[offset, offset + len)` 区间。
    ///
    /// 这是流式播放的基础：播放器 seek 到哪就只取哪一段。
    /// 返回值不能超过请求长度。服务端忽略 `Range` 时，只能有界读取文件前缀，
    /// 非零偏移应报不支持；不得整文件缓冲或扫描到 offset，否则大文件 seek 会
    /// 耗尽内存或带宽。206 必须核验范围和长度，避免把错误字节写进缓存。
    ///
    /// # Errors
    ///
    /// 网络失败、越界或文件不存在时返回。
    async fn read_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>>;

    /// 在服务端搜索。
    ///
    /// # 这个方法为什么不能并进 `list`
    ///
    /// **它会把搜索词发到服务端。** 用户在 omy 里搜「离婚协议」，这个词就到了
    /// Telegram 的服务器上。并进 `list` 的话，前端无从区分某次查询到底有没有
    /// 把词发出去，也就没法在界面上如实告诉用户——而这正是必须让用户知情的事。
    ///
    /// 所以它是独立方法，且只有 `capabilities().search` 为真的位置才该被调用。
    ///
    /// # 返回的是候选集，不是最终结果
    ///
    /// 服务端搜的是消息文字与说明，**不保证匹配文件名**，而 omy 加密文件的
    /// 真实文件名服务端永远不可能有（那是加密掉的东西，上传它等于白加密）。
    /// 所以调用方拿到的是一个缩小后的候选集，精确匹配要在本地按解出来的
    /// 真实文件名再做一轮。
    ///
    /// `dir_id` 为空表示在整个位置里搜。
    ///
    /// # Errors
    ///
    /// 位置不支持搜索、网络失败或被限流时返回。
    async fn search(&self, dir_id: &str, query: &str, limit: usize) -> Result<Vec<Entry>> {
        let _ = (dir_id, query, limit);
        Err(crate::Error::Unsupported("search"))
    }

    /// 若该存储的目标条目 ID 可由目录与文件名确定，返回该 ID。
    ///
    /// WebDAV 这类路径型存储可返回路径，供失败后精确清理；Telegram 的条目 ID
    /// 由服务端分配的消息号组成，发送前无法预知，保持 `None`。调用方不得用
    /// “重新列目录并按名字找”替代——并发上传同名文件时可能删错对象。
    fn child_id(&self, dir_id: &str, name: &str) -> Option<String> {
        let _ = (dir_id, name);
        None
    }

    /// 目录里叫这个名字的条目，没有时返回 `None`。
    ///
    /// 默认列一遍目录；能按路径直接问的驱动应当覆盖，目录里有几万个文件时
    /// 逐个上传会把同一份列表拉几万遍。
    ///
    /// # Errors
    ///
    /// 网络失败、认证失败或目录不存在时返回。
    async fn lookup(&self, dir_id: &str, name: &str) -> Result<Option<Entry>> {
        Ok(self.list(dir_id).await?.into_iter().find(|e| e.name == name))
    }

    /// 查询一个源条目在“下载后重新上传”时应保留的媒体语义。
    ///
    /// 默认没有额外语义。Telegram 会从原消息的 document attributes 解析，
    /// 避免仅凭扩展名猜视频/音频/GIF。
    async fn upload_media_hint(&self, id: &str) -> Result<Option<UploadMediaHint>> {
        let _ = id;
        Ok(None)
    }

    /// 上传一个文件。
    ///
    /// # Errors
    ///
    /// 位置只读、网络失败或空间不足时返回。
    async fn write(&self, dir_id: &str, name: &str, data: &[u8]) -> Result<Entry> {
        let _ = (dir_id, name, data);
        Err(crate::Error::Unsupported("write"))
    }

    /// 从异步字节流上传一个已知长度的文件。
    ///
    /// 远程位置间复制必须走这个入口；先聚合成 `Vec<u8>` 会让内存占用随文件大小
    /// 增长，所谓“内存中上传”最终只是把磁盘爆满换成内存爆满。默认实现保持兼容，
    /// 但会整份读入内存；真正声明 `write=true` 的网络驱动应覆盖它。
    ///
    /// # Errors
    ///
    /// 流读取失败、长度与声明不符，或目标写入失败时返回。
    async fn write_stream(
        &self,
        dir_id: &str,
        name: &str,
        size: u64,
        mut reader: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Result<Entry> {
        let capacity = usize::try_from(size).unwrap_or(0);
        let mut data = Vec::with_capacity(capacity);
        reader.read_to_end(&mut data).await?;
        if data.len() as u64 != size {
            return Err(crate::Error::Protocol(format!(
                "流长度不符：声明 {size} 字节，实际 {} 字节",
                data.len()
            )));
        }
        self.write(dir_id, name, &data).await
    }

    /// 带可选媒体语义上传字节流。
    ///
    /// 默认忽略提示并走普通流式写入；只有能表达媒体语义的目标驱动需要覆盖。
    async fn write_stream_with_hint(
        &self,
        dir_id: &str,
        name: &str,
        size: u64,
        reader: Box<dyn AsyncRead + Unpin + Send>,
        hint: Option<&UploadMediaHint>,
    ) -> Result<Entry> {
        let _ = hint;
        self.write_stream(dir_id, name, size, reader).await
    }

    /// 删除。
    ///
    /// # Errors
    ///
    /// 位置只读或目标不存在时返回。
    async fn delete(&self, id: &str) -> Result<()> {
        let _ = id;
        Err(crate::Error::Unsupported("delete"))
    }

    /// 重命名或移动到新名字。
    ///
    /// # Errors
    ///
    /// 位置只读或目标不存在时返回；新名字已被占用而 `existing` 要求拒绝时返回
    /// [`crate::Error::AlreadyExists`]。
    async fn rename(&self, id: &str, new_name: &str, existing: OnExisting) -> Result<()> {
        let _ = (id, new_name, existing);
        Err(crate::Error::Unsupported("rename"))
    }

    /// 新建目录。
    ///
    /// # Errors
    ///
    /// 位置只读或同名已存在时返回。
    async fn create_dir(&self, parent_id: &str, name: &str) -> Result<Entry> {
        let _ = (parent_id, name);
        Err(crate::Error::Unsupported("create_dir"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ReadOnlyStore;

    impl RemoteStore for ReadOnlyStore {
        fn capabilities(&self) -> Capabilities {
            Capabilities::read_only()
        }
        fn describe(&self) -> String {
            String::from("test")
        }
        async fn list(&self, _dir_id: &str) -> Result<Vec<Entry>> {
            Ok(Vec::new())
        }
        async fn read_range(&self, _id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    /// 没实现的写操作必须报 `Unsupported`，而不是静默成功。
    ///
    /// 不这样会怎样：默认实现若返回 `Ok(())`，删除会「成功」但文件还在，
    /// 用户以为删掉了——而这类错觉在加密工具里可能导致他去删本地副本。
    #[test]
    fn unimplemented_writes_report_unsupported() {
        let s = ReadOnlyStore;
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("建运行时");
        assert!(matches!(
            rt.block_on(s.delete("x")),
            Err(crate::Error::Unsupported("delete"))
        ));
        assert!(matches!(
            rt.block_on(s.write("", "a", b"1")),
            Err(crate::Error::Unsupported("write"))
        ));
        assert!(matches!(
            rt.block_on(s.rename("x", "y", OnExisting::Refuse)),
            Err(crate::Error::Unsupported("rename"))
        ));
    }

    /// 只读位置的能力位图要与实际行为一致。
    #[test]
    fn caps_match_behaviour() {
        let s = ReadOnlyStore;
        assert!(!s.capabilities().any_write());
    }

    /// 可重试与不可重试要分开。
    ///
    /// 不这样会怎样：认证失败被当成可重试，界面会重试几次才报错，
    /// 而真正该做的是弹出重新登录。
    #[test]
    fn retryable_classification() {
        assert!(crate::Error::RateLimited.is_retryable());
        assert!(crate::Error::Network(String::from("timeout")).is_retryable());
        assert!(!crate::Error::Unauthorized.is_retryable());
        assert!(!crate::Error::NotFound(String::from("a")).is_retryable());
    }
}
