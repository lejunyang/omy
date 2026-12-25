//! 取文件的一个分片，并处理服务端让我们「换个问法再来」的三种情况。
//!
//! grammers 的 `iter_download` 会处理前两种，但它在 CDN 重定向上 panic，也不能从
//! 任意位置开始读，所以我们自己发 `upload.getFile`，这几种情况也得自己处理：
//!
//! 1. **文件在别的数据中心**（303）：换过去问。
//! 2. **那个数据中心还不认识我们**（`AUTH_KEY_UNREGISTERED`）：把登录授权带过去。
//! 3. **下载位置过期了**（`FILE_REFERENCE_*`）：重新取一次那条消息，拿新的位置。
//!
//! 网络部分抽成 [`FileRpc`]，这样不用真实账号也能测各种应答的先后顺序。

use grammers_client::{InvocationError, tl};

use super::dc::migrate_target;
use super::store::{CDN_REDIRECT, CachedMedia, map_rpc};
use crate::{Error, Result};

/// 取分片要用到的三个网络动作。
pub(super) trait FileRpc {
    /// 问某个数据中心要一片；`dc` 为空时问账号所在的那个。
    async fn get(
        &self,
        dc: Option<i32>,
        location: &tl::enums::InputFileLocation,
        offset: i64,
        limit: i32,
    ) -> std::result::Result<tl::enums::upload::File, InvocationError>;
    /// 让 `dc` 认得这个账号。
    async fn authorize(&self, dc: i32) -> std::result::Result<(), InvocationError>;
    /// 重新取那条消息，拿到没过期的下载位置。
    async fn refresh(&self) -> Result<CachedMedia>;
}

/// 取一片。`media` 里的数据中心与位置会更新成实际可用的，供后续分片直接用。
///
/// 每种情况只处理一次：服务端若一直给同样的答复，重复下去只会没完没了地请求。
///
/// # Errors
///
/// 网络失败、限流、没有权限、消息已删或文件已被替换时返回。
pub(super) async fn fetch_part<R: FileRpc>(
    rpc: &R,
    media: &mut CachedMedia,
    offset: i64,
    limit: i32,
) -> Result<Vec<u8>> {
    let (mut moved, mut authorized, mut refreshed) = (false, false, false);
    loop {
        let e = match rpc.get(media.dc, &media.location, offset, limit).await {
            Ok(tl::enums::upload::File::File(f)) => return Ok(f.bytes),
            Ok(tl::enums::upload::File::CdnRedirect(_)) => {
                return Err(Error::Unsupported(CDN_REDIRECT));
            }
            Err(e) => e,
        };
        if let Some(dc) = migrate_target(&e)
            && !moved
        {
            moved = true;
            media.dc = Some(dc);
            continue;
        }
        if let InvocationError::Rpc(r) = &e {
            // 账号自己的数据中心也这么说，那就是真的登出了，不能去「带授权」
            if let Some(dc) = media.dc
                && r.name == "AUTH_KEY_UNREGISTERED"
                && !authorized
            {
                authorized = true;
                rpc.authorize(dc).await.map_err(|e| map_rpc(&e))?;
                continue;
            }
            if r.name.starts_with("FILE_REFERENCE_") && !refreshed {
                refreshed = true;
                let fresh = rpc.refresh().await?;
                // 消息被编辑成了另一个文件：接着读会把两份内容拼在一起
                if fresh.size != media.size {
                    return Err(Error::Conflict);
                }
                media.location = fresh.location;
                continue;
            }
        }
        return Err(map_rpc(&e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 位置里的 `file_reference` 用来分辨是旧的还是刷新后的。
    fn media(reference: &[u8], size: u64) -> CachedMedia {
        CachedMedia {
            location: tl::types::InputDocumentFileLocation {
                id: 1,
                access_hash: 2,
                file_reference: reference.to_vec(),
                thumb_size: String::new(),
            }
            .into(),
            size,
            dc: None,
        }
    }

    fn is_old(location: &tl::enums::InputFileLocation) -> bool {
        matches!(location, tl::enums::InputFileLocation::InputDocumentFileLocation(d)
            if d.file_reference == b"old")
    }

    /// 文件在 5 号、位置会过期的服务端。
    struct Server {
        /// 5 号认不认得这个账号。
        known: Mutex<bool>,
        /// 带授权有没有用。
        accepts: bool,
        /// 刷新后的文件大小。
        fresh_size: u64,
        calls: Mutex<Vec<String>>,
    }

    impl Server {
        fn new() -> Self {
            Self {
                known: Mutex::new(false),
                accepts: true,
                fresh_size: 9,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn log(&self, s: String) {
            self.calls.lock().expect("记录").push(s);
        }
    }

    fn rpc(code: i32, message: &str) -> InvocationError {
        InvocationError::Rpc(
            tl::types::RpcError { error_code: code, error_message: message.to_owned() }.into(),
        )
    }

    impl FileRpc for Server {
        async fn get(
            &self,
            dc: Option<i32>,
            location: &tl::enums::InputFileLocation,
            offset: i64,
            _limit: i32,
        ) -> std::result::Result<tl::enums::upload::File, InvocationError> {
            self.log(format!("get {dc:?} {offset}"));
            if dc != Some(5) {
                return Err(rpc(303, "FILE_MIGRATE_5"));
            }
            if !*self.known.lock().expect("授权") {
                return Err(rpc(401, "AUTH_KEY_UNREGISTERED"));
            }
            if is_old(location) {
                return Err(rpc(400, "FILE_REFERENCE_EXPIRED"));
            }
            Ok(tl::enums::upload::File::File(tl::types::upload::File {
                r#type: tl::enums::storage::FileType::FilePartial,
                mtime: 0,
                bytes: b"content".to_vec(),
            }))
        }
        async fn authorize(&self, dc: i32) -> std::result::Result<(), InvocationError> {
            self.log(format!("authorize {dc}"));
            *self.known.lock().expect("授权") = self.accepts;
            Ok(())
        }
        async fn refresh(&self) -> Result<CachedMedia> {
            self.log(String::from("refresh"));
            Ok(media(b"new", self.fresh_size))
        }
    }

    /// 三种情况连着出现也要走通，并且记住结果。
    ///
    /// 不这样会怎样：别的数据中心里的文件有缩略图却打不开；排队久了的任务成片
    /// 报「找不到」，重试也没用。
    #[tokio::test]
    async fn follows_the_file_and_refreshes_an_expired_location() {
        let server = Server::new();
        let mut m = media(b"old", 9);
        assert_eq!(fetch_part(&server, &mut m, 0, 4096).await.expect("第一片"), b"content");
        assert!(!is_old(&m.location), "新位置要留给后面的分片");

        server.calls.lock().expect("记录").clear();
        fetch_part(&server, &mut m, 4096, 4096).await.expect("第二片");
        assert_eq!(
            *server.calls.lock().expect("记录"),
            ["get Some(5) 4096"],
            "后面的分片要直接问对地方，不然每片都多跑好几趟"
        );
    }

    /// 服务端反复给同样的答复时必须停下来。
    ///
    /// 不这样会怎样：一个打不开的文件会让我们不停地请求，账号因此被限流。
    #[tokio::test]
    async fn gives_up_when_the_answer_does_not_change() {
        let server = Server { accepts: false, ..Server::new() };
        let e = fetch_part(&server, &mut media(b"new", 9), 0, 4096).await.expect_err("不认");
        assert!(matches!(e, Error::Unauthorized), "{e:?}");
        assert!(server.calls.lock().expect("记录").len() <= 4);
    }

    /// 刷新后发现文件换了，不能接着读。
    ///
    /// 不这样会怎样：前半截是旧文件、后半截是新文件，拼出来的东西谁也打不开。
    #[tokio::test]
    async fn a_replaced_file_is_not_spliced() {
        let server = Server { fresh_size: 10, ..Server::new() };
        let e = fetch_part(&server, &mut media(b"old", 9), 0, 4096).await.expect_err("换了");
        assert!(matches!(e, Error::Conflict), "{e:?}");
    }
}
