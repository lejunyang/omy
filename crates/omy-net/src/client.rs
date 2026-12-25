//! 访问端：列出对方共享的文件，按需取头部与内容。
//!
//! 图形界面与命令行共用。两边的差别只在「一条请求怎么发」：命令行直接用信道，
//! 图形界面还要管超时、断线重连与锁定，所以抽成 [`Requester`]。

use crate::channel::Channel;
use crate::error::{NetError, Result};
use crate::wire::{Entry, Handle, MAX_READ_LEN, Request, Response};
use std::future::Future;

/// 能发一条请求并等回应答的东西。对方返回错误响应时应给出 [`NetError::Remote`]。
pub trait Requester {
    /// 发送并等待应答。
    fn request(&mut self, req: &Request) -> impl Future<Output = Result<Response>> + Send;
}

impl<S> Requester for Channel<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    async fn request(&mut self, req: &Request) -> Result<Response> {
        Channel::request(self, req).await
    }
}

/// 列出对方共享的全部文件。
///
/// 头部较大的条目 `header` 是空的，需要时再用 [`fill_header`] 取：视频和带缩略图
/// 的照片头部有几十 KB，全塞进列表会超出单条消息的上限。
///
/// # Errors
///
/// 网络失败、对方返回错误或应答不合法时返回。
pub async fn list(r: &mut impl Requester) -> Result<Vec<Entry>> {
    let mut all: Vec<Entry> = Vec::new();
    loop {
        let after = all.last().map(|e| e.handle);
        match r.request(&Request::ListPage { after }).await {
            Ok(Response::ListPage { entries, more }) => {
                let progressed = entries.first().is_none_or(|e| after.is_none_or(|a| e.handle > a))
                    && entries.windows(2).all(|w| matches!(w, [a, b] if a.handle < b.handle));
                // 不往前走就会一直要下去，永远停不下来
                if !progressed || (more && entries.is_empty()) {
                    return Err(NetError::MalformedFrame);
                }
                all.extend(entries);
                if !more {
                    return Ok(all);
                }
            }
            Ok(_) => return Err(NetError::MalformedFrame),
            // 旧版对端不认识分页，退回一次给全的老请求
            Err(NetError::Remote { code: "BAD_REQUEST", .. }) if after.is_none() => {
                return match r.request(&Request::List).await? {
                    Response::ListOk { entries } => Ok(entries),
                    _ => Err(NetError::MalformedFrame),
                };
            }
            Err(e) => return Err(e),
        }
    }
}

/// 把列表里没带上的头部补齐。
///
/// # Errors
///
/// 网络失败，或对方给的长度与实际不符时返回。
pub async fn fill_header(r: &mut impl Requester, e: &mut Entry) -> Result<()> {
    if e.header.len() as u64 == u64::from(e.header_len) {
        return Ok(());
    }
    // 长度由对方说了算，不设上限的话一个条目就能吃光内存
    if e.header_len > omy_core::header::parse_limits::MAX_HEADER_LEN {
        return Err(NetError::MalformedFrame);
    }
    let mut head = Vec::new();
    read_range(r, e.handle, 0, u64::from(e.header_len), &mut |b| {
        head.extend_from_slice(b);
        Ok(())
    })
    .await?;
    if head.len() as u64 != u64::from(e.header_len) {
        return Err(NetError::MalformedFrame);
    }
    e.header = head;
    Ok(())
}

/// 读 `[offset, offset + len)` 的密文，每到一段就交给 `sink`，返回实际读到多少。
///
/// 读到对方文件末尾时会少于 `len`，是否算错由调用方判断。
///
/// # Errors
///
/// 网络失败、对方返回错误，或 `sink` 报错时返回。
pub async fn read_range(
    r: &mut impl Requester,
    handle: Handle,
    offset: u64,
    len: u64,
    sink: &mut (dyn FnMut(&[u8]) -> Result<()> + Send),
) -> Result<u64> {
    let mut done = 0u64;
    while done < len {
        // 单次 READ 有协议上限，超过要拆成多条
        let want = u32::try_from(len.saturating_sub(done)).unwrap_or(MAX_READ_LEN).min(MAX_READ_LEN);
        let req = Request::Read { handle, offset: offset.saturating_add(done), len: want };
        match r.request(&req).await? {
            // 空响应表示读到文件末尾，不跳出就会无限发请求
            Response::ReadOk { data } if data.is_empty() => break,
            Response::ReadOk { data } if data.len() as u64 <= u64::from(want) => {
                sink(&data)?;
                done = done.saturating_add(data.len() as u64);
            }
            _ => return Err(NetError::MalformedFrame),
        }
    }
    Ok(done)
}
