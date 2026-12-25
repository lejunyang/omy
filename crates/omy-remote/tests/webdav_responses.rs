//! 真实 TCP 响应容错：正规 dav-server 不会生成畸形范围头，必须在协议边界注入。
use std::time::Duration;

use omy_remote::webdav::{WebDavConfig, WebDavStore};
use omy_remote::{Error, RemoteStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

struct Fixture {
    store: WebDavStore,
    request: oneshot::Receiver<String>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fixture(response: String, keep_open: bool) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("随机端口");
    let address = listener.local_addr().expect("地址");
    let (send, request) = oneshot::channel();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("接请求");
        let _ = send.send(request_head(&mut socket).await);
        // 客户端可在读头后立即拒绝，服务端写失败也是预期的取消行为。
        let _ = socket.write_all(response.as_bytes()).await;
        if keep_open {
            std::future::pending::<()>().await;
        }
    });
    let store = WebDavStore::new(WebDavConfig {
        base_url: format!("http://{address}/"),
        username: "u".into(),
        password: "p".into(),
        writable: true,
        timeout: Duration::from_secs(3),
        ..WebDavConfig::default()
    })
    .expect("客户端");
    Fixture {
        store,
        request,
        task,
    }
}

async fn request_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    loop {
        request.push(socket.read_u8().await.expect("请求头"));
        if request.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(request).expect("HTTP 头")
}

fn response(status: u16, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}\r\n{body}")
}

/// 不这样会怎样：错误偏移、伪造长度或截断响应会被当成有效密文并长期缓存。
#[tokio::test]
async fn partial_ranges_validate_headers_and_body() {
    for headers in [
        "Content-Length: 3\r\n",
        "Content-Range: bytes 1-3/10\r\nContent-Length: 3\r\n",
        "Content-Range: bytes 2-5/10\r\n",
        "Content-Range: bytes 2-1/10\r\n",
        "Content-Range: bytes 2-4/4\r\n",
        "Content-Range: bytes 2-3/10\r\n",
        "Content-Range: items 2-4/10\r\n",
        "Content-Range: bytes +2-4/10\r\n",
        "Content-Range: bytes 2-4/18446744073709551616\r\n",
        "Content-Range: bytes 2-4/10\r\nContent-Length: 4\r\n",
        "Content-Range: bytes 2-4/10\r\nContent-Encoding: gzip\r\n",
    ] {
        let f = fixture(response(206, headers, "cde"), false).await;
        assert!(
            matches!(
                f.store.read_range("/f", 2, 3).await,
                Err(Error::Protocol(_))
            ),
            "畸形 206 必须拒绝：{headers}"
        );
    }
    for body in ["cd", "cdef"] {
        let f = fixture(
            response(206, "Content-Range: bytes 2-4/10\r\n", body),
            false,
        )
        .await;
        assert!(
            matches!(
                f.store.read_range("/f", 2, 3).await,
                Err(Error::Protocol(_))
            ),
            "实际长度不符必须拒绝：{body}"
        );
    }
    let f = fixture(
        response(
            206,
            "Content-Range: bytes 2-4/10\r\nContent-Length: 3\r\n",
            "cd",
        ),
        false,
    )
    .await;
    assert!(
        matches!(f.store.read_range("/f", 2, 3).await, Err(Error::Network(_))),
        "Content-Length 尚未读满就断线必须报告网络失败"
    );
}

/// 不这样会怎样：文件尾短读被误报损坏，或超过 u32 的偏移被截断成文件开头。
#[tokio::test]
async fn valid_ranges_include_eof_and_large_offsets() {
    for (header, offset, len, body) in [
        ("bytes 2-4/10", 2, 3, "cde"),
        ("bytes 8-9/10", 8, 20, "ij"),
        ("bytes 2-4/*", 2, 3, "cde"),
        (
            "bytes 8589934592-8589934594/1099511627776",
            8_589_934_592,
            3,
            "xyz",
        ),
        (
            "bytes 18446744073709551615-18446744073709551615/*",
            u64::MAX,
            1,
            "z",
        ),
    ] {
        let f = fixture(
            response(
                206,
                &format!(
                    "Content-Range: {header}\r\nContent-Length: {}\r\n",
                    body.len()
                ),
                body,
            ),
            false,
        )
        .await;
        assert_eq!(
            f.store
                .read_range("/f", offset, len)
                .await
                .expect("合法范围"),
            body.as_bytes(),
            "只能返回请求偏移的字节"
        );
    }
}

/// 不这样会怎样：忽略 Range 的 TB 级文件会被全量缓冲，或者 seek 扫过全部前缀。
#[tokio::test]
async fn ignored_range_is_bounded_even_without_eof() {
    for headers in ["Content-Length: 1099511627776\r\n", ""] {
        let f = fixture(response(200, headers, "abcdefgh"), true).await;
        let got = tokio::time::timeout(Duration::from_secs(1), f.store.read_range("/f", 0, 3))
            .await
            .expect("前缀不能等待整文件 EOF")
            .expect("有界前缀");
        assert_eq!(got, b"abc", "不能返回超出请求的字节");
        let f = fixture(response(200, headers, ""), true).await;
        let got = tokio::time::timeout(
            Duration::from_secs(1),
            f.store.read_range("/f", 8_589_934_592, 3),
        )
        .await
        .expect("非零偏移不能消费响应体");
        assert!(
            matches!(got, Err(Error::Unsupported("range_read"))),
            "随机读取无 Range 的服务端必须明确报不支持"
        );
    }
    let f = fixture(response(200, "Content-Length: 2\r\n", "ab"), false).await;
    assert_eq!(
        f.store.read_range("/f", 0, 3).await.expect("文件尾"),
        b"ab",
        "完整文件小于请求时允许短读"
    );
    for (status, headers) in [(200, "Content-Range: bytes 0-2/3\r\n"), (204, "")] {
        let f = fixture(response(status, headers, ""), false).await;
        assert!(
            matches!(
                f.store.read_range("/f", 0, 3).await,
                Err(Error::Protocol(_))
            ),
            "不能把其它成功状态当有效区间"
        );
    }
}

/// 不这样会怎样：鉴权与限流不能触发正确处理，中文特殊字符路径会读到其它对象。
#[tokio::test]
async fn request_encoding_and_error_classification() {
    let mut f = fixture(
        response(
            206,
            "Content-Range: bytes 2-4/10\r\nContent-Length: 3\r\n",
            "cde",
        ),
        false,
    )
    .await;
    f.store
        .read_range("/影视/中文 #%.omy", 2, 3)
        .await
        .expect("中文路径");
    let request = (&mut f.request).await.expect("请求留痕");
    assert!(
        request.starts_with("GET /%E5%BD%B1%E8%A7%86/%E4%B8%AD%E6%96%87%20%23%25.omy HTTP/1.1"),
        "中文和保留字符应只编码一次：{request}"
    );
    let lower = request.to_ascii_lowercase();
    assert!(lower.contains("range: bytes=2-4\r\n"), "必须发送精确范围");
    assert!(
        lower.contains("accept-encoding: identity\r\n"),
        "压缩会破坏字节偏移"
    );
    assert!(
        request.contains("authorization: Basic dTpw\r\n"),
        "Range GET 也需要认证"
    );
    for status in [401, 403, 404, 429, 416] {
        let f = fixture(response(status, "Content-Length: 0\r\n", ""), false).await;
        let error = f.store.read_range("/f", 2, 3).await.expect_err("错误状态");
        assert!(
            matches!(
                (status, error),
                (401, Error::Unauthorized)
                    | (403, Error::Forbidden)
                    | (404, Error::NotFound(_))
                    | (429, Error::RateLimited)
                    | (416, Error::Protocol(_))
            ),
            "状态分类必须准确：{status}"
        );
    }
}

/// 不这样会怎样：溢出 Range 被饱和成另一个区间；零长度请求仍触发网络。
#[tokio::test]
async fn empty_and_overflow_ranges_do_not_send_requests() {
    let store = WebDavStore::new(WebDavConfig {
        base_url: "http://127.0.0.1:1/".into(),
        ..WebDavConfig::default()
    })
    .expect("构造");
    assert!(
        store
            .read_range("/f", u64::MAX, 0)
            .await
            .expect("不应联网")
            .is_empty(),
        "空范围无需网络"
    );
    assert!(
        matches!(
            store.read_range("/f", u64::MAX, 2).await,
            Err(Error::Protocol(_))
        ),
        "溢出必须在发请求前拒绝"
    );
    assert!(
        matches!(
            store.read_range("/f", 0, u64::MAX).await,
            Err(Error::Protocol(_))
        ),
        "不可表示的缓冲长度必须提前拒绝"
    );
}

/// 不这样会怎样：网络故障被当成允许写入；只允许 PUT 的服务器却亮起删除按钮。
#[tokio::test]
async fn options_capabilities_only_narrow_and_network_failure_is_visible() {
    let (store, task) = serving(|mut socket| async move {
        let _ = request_head(&mut socket).await;
        let reply = response(200, "Allow: get, propfind, PUT\r\nContent-Length: 0\r\n", "");
        let _ = socket.write_all(reply.as_bytes()).await;
    })
    .await;
    let caps = store.effective_capabilities("/").await.expect("有效能力");
    task.abort();
    assert!(caps.write && caps.range_read, "PUT 和已有读能力必须保留");
    assert!(
        !caps.delete && !caps.rename && !caps.create_dir && !caps.random_write,
        "Allow 没列出的写能力不得伪造"
    );
    for status in [405, 501] {
        let f = fixture(response(status, "Content-Length: 0\r\n", ""), false).await;
        assert_eq!(
            f.store
                .effective_capabilities("/")
                .await
                .expect("不支持 OPTIONS 的兼容回退"),
            f.store.capabilities(),
            "明确不支持 OPTIONS 才能退回配置上界"
        );
    }
    let f = fixture(String::new(), false).await;
    assert!(
        matches!(
            f.store.effective_capabilities("/").await,
            Err(Error::Network(_))
        ),
        "OPTIONS 断线不能当成已确认可写"
    );
    for status in [401, 403, 429, 503] {
        let f = fixture(response(status, "Content-Length: 0\r\n", ""), false).await;
        let error = f
            .store
            .effective_capabilities("/")
            .await
            .expect_err("权限/网络错误");
        assert!(
            matches!(
                (status, error),
                (401, Error::Unauthorized)
                    | (403, Error::Forbidden)
                    | (429, Error::RateLimited)
                    | (503, Error::Network(_))
            ),
            "OPTIONS 也必须保留准确错误分类"
        );
    }
}

/// 不这样会怎样：503 被分成永久协议错误，GET/PROPFIND 无法走网络重试。
#[tokio::test]
async fn http_and_dav_server_failures_are_retryable() {
    for status in [500, 502, 503, 504] {
        let f = fixture(response(status, "Content-Length: 0\r\n", ""), false).await;
        assert!(
            matches!(f.store.read_range("/f", 0, 3).await, Err(Error::Network(_))),
            "GET {status} 应允许网络重试"
        );
        let f = fixture(response(status, "Content-Length: 0\r\n", ""), false).await;
        assert!(
            matches!(f.store.list("/").await, Err(Error::Network(_))),
            "PROPFIND {status} 应允许网络重试"
        );
    }
}

/// 不这样会怎样：服务端抢先回 201，源流尚未完整发送就被标成上传成功。
#[tokio::test]
async fn premature_upload_success_does_not_commit_unread_source() {
    let f = fixture(response(201, "Content-Length: 0\r\n", ""), false).await;
    let (_writer, reader) = tokio::io::duplex(64);
    assert!(
        f.store
            .write_stream("/", "f", 3, Box::new(reader))
            .await
            .is_err(),
        "响应成功还必须确认源流完整，不能把空的远端对象标成完成"
    );
}

/// 不这样会怎样：302 的短期下载 URL 被记成文件身份，第二次读还会使用过期签名。
#[tokio::test]
async fn rotating_redirect_urls_are_resolved_from_stable_path_each_time() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("随机端口");
    let address = listener.local_addr().expect("地址");
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for step in 0..4 {
            let (mut socket, _) = listener.accept().await.expect("下一请求");
            requests.push(request_head(&mut socket).await);
            let reply = if step % 2 == 0 {
                response(
                    302,
                    &format!(
                        "Location: /download?token={}\r\nContent-Length: 0\r\n",
                        step / 2
                    ),
                    "",
                )
            } else {
                response(
                    206,
                    "Content-Range: bytes 0-2/3\r\nContent-Length: 3\r\n",
                    "abc",
                )
            };
            socket.write_all(reply.as_bytes()).await.expect("响应");
        }
        requests
    });
    let store = WebDavStore::new(WebDavConfig {
        base_url: format!("http://{address}/"),
        ..WebDavConfig::default()
    })
    .expect("客户端");
    for _ in 0..2 {
        assert_eq!(
            store
                .read_range("/stable/file.omy", 0, 3)
                .await
                .expect("重定向范围读取"),
            b"abc",
            "签名变化不应改变对象字节"
        );
    }
    let requests = task.await.expect("请求留痕");
    assert!(
        requests[0].starts_with("GET /stable/file.omy ")
            && requests[2].starts_with("GET /stable/file.omy "),
        "每次都从稳定路径重新解析下载地址"
    );
    assert!(
        requests[1].starts_with("GET /download?token=0 ")
            && requests[3].starts_with("GET /download?token=1 "),
        "每次必须使用新签名"
    );
    assert!(
        requests
            .iter()
            .all(|s| s.to_ascii_lowercase().contains("range: bytes=0-2\r\n")),
        "重定向不能丢失范围头"
    );
}

/// 按 `serve` 处理每条连接的服务端，返回超时为 300 毫秒的客户端。
async fn serving<F, Fut>(serve: F) -> (WebDavStore, tokio::task::JoinHandle<()>)
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("随机端口");
    let address = listener.local_addr().expect("地址");
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve(socket));
        }
    });
    let store = WebDavStore::new(WebDavConfig {
        base_url: format!("http://{address}/"),
        writable: true,
        timeout: Duration::from_millis(300),
        ..WebDavConfig::default()
    })
    .expect("客户端");
    (store, task)
}

/// 只要还在往前走，传多久都不算超时；真的卡住才放弃。
///
/// 不这样会怎样：按总时限算的话，10 Mbps 上行时三十几兆以上的文件永远传不上去，
/// 重试多少次都一样。
#[tokio::test]
async fn only_a_stalled_transfer_times_out() {
    // 每 100 毫秒收一点，总时长是超时的好几倍，收完再等一会儿才答复
    let (slow, a) = serving(|mut socket| async move {
        let _ = request_head(&mut socket).await;
        let mut left = 600_000usize;
        let mut buf = vec![0u8; 100_000];
        while left > 0 {
            let n = left.min(buf.len());
            if socket.read_exact(&mut buf[..n]).await.is_err() {
                return;
            }
            left -= n;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = socket.write_all(response(201, "Content-Length: 0\r\n", "").as_bytes()).await;
    })
    .await;
    slow.write("/", "big.bin", &vec![7u8; 600_000]).await.expect("一直有进展就不该超时");

    // 源暂停（用户点了暂停，或另一端下载得慢）时是网络在等我们，也不算
    let (mut writer, reader) = tokio::io::duplex(64);
    let feed = async {
        writer.write_all(b"half").await.expect("前半");
        tokio::time::sleep(Duration::from_millis(900)).await;
        writer.write_all(b"done").await.expect("后半");
        drop(writer);
    };
    let (quick, b) = serving(|mut socket| async move {
        let _ = request_head(&mut socket).await;
        let mut body = [0u8; 8];
        if socket.read_exact(&mut body).await.is_ok() {
            let _ = socket.write_all(response(201, "Content-Length: 0\r\n", "").as_bytes()).await;
        }
    })
    .await;
    let (sent, ()) = tokio::join!(quick.write_stream("/", "f", 8, Box::new(reader)), feed);
    sent.expect("暂停期间不能判超时");

    // 下载同理：每块之间都没超时，加起来超过也没关系
    let (drip, c) = serving(|mut socket| async move {
        let _ = request_head(&mut socket).await;
        let head = "HTTP/1.1 206 Test\r\nContent-Range: bytes 0-5/6\r\nContent-Length: 6\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        for byte in b"abcdef" {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = socket.write_all(&[*byte]).await;
        }
    })
    .await;
    assert_eq!(drip.read_range("/f", 0, 6).await.expect("慢速下载"), b"abcdef");

    // 服务端完全不收了：必须放弃，不能永远挂着
    let (stuck, d) = serving(|mut socket| async move {
        let _ = request_head(&mut socket).await;
        std::future::pending::<()>().await;
    })
    .await;
    let endless = tokio::io::AsyncReadExt::take(tokio::io::repeat(1), 1 << 30);
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        stuck.write_stream("/", "f", 1 << 30, Box::new(endless)),
    )
    .await
    .expect("不能一直挂着");
    assert!(matches!(outcome, Err(Error::Network(_))), "{outcome:?}");
    for task in [a, b, c, d] {
        task.abort();
    }
}

/// 目录自己不列 PUT 时，要问「能不能在里面新建」才算数。
///
/// 不这样会怎样：Go 官方 WebDAV 库对已存在的目录不列 PUT，基于它的 AList、rclone
/// 全被当成只读，界面上没有上传按钮。
#[tokio::test]
async fn a_directory_that_does_not_list_put_can_still_be_writable() {
    // `inside` 是不存在的子路径的 Allow
    let caps_with = async |inside: &'static str| {
        let (store, task) = serving(move |mut socket| async move {
            let head = request_head(&mut socket).await;
            let allow = if head.contains(".omy-upload-probe") {
                inside
            } else {
                "OPTIONS, LOCK, DELETE, PROPPATCH, COPY, MOVE, UNLOCK, PROPFIND"
            };
            let reply = response(200, &format!("Allow: {allow}\r\nContent-Length: 0\r\n"), "");
            let _ = socket.write_all(reply.as_bytes()).await;
        })
        .await;
        let caps = store.effective_capabilities("/dir").await.expect("能力");
        task.abort();
        caps
    };
    let go = caps_with("OPTIONS, LOCK, PUT, MKCOL").await;
    assert!(go.write && go.create_dir && go.delete && go.rename, "{go:?}");
    let readonly = caps_with("OPTIONS, PROPFIND").await;
    assert!(!readonly.write && !readonly.create_dir, "{readonly:?}");
}
