//! 驱动边界用真实 TCP 请求验证；不借宿主飞书账户。
use std::sync::Arc;
use super::auth::{Account, AppCredentials, OAuthClient, Tokens, now};
use super::session::{Identity, Session};
use super::store::{FeishuConfig, FeishuStore};
use super::tests::{MemoryProtector, Server, Temp};
use crate::{Error, PlaceStore, RemoteStore};

struct Fixture { store: PlaceStore, server: Server, _temp: Temp }
async fn fixture(responses: Vec<String>, writable: bool) -> Fixture {
    let server = Server::raw(responses).await;
    let temp = Temp::new();
    let identity = Identity { app_id:"cli_drive_test".into(),account_id:crate::virtuals::random_id(),root_folder:"rootfolder".into() };
    let path = Session::path(&temp.0.join("config.toml"), "p1").expect("会话路径");
    let oauth = OAuthClient::testing(&server.base);
    let session = Arc::new(Session::new(path, identity.clone(), Arc::new(MemoryProtector::default()), oauth.clone()));
    session.save_authorized(AppCredentials::new(identity.app_id.clone(), "APP-SECRET".into()).expect("应用"),
        Account {account_id:identity.account_id.clone(),name:"测试".into()}, Tokens {access_token:"ACCESS-TEST".into(),refresh_token:None,expires_at:now()+3600,refresh_expires_at:None,scope:if writable {"drive:drive"} else {"drive:drive:readonly"}.into()}).await.expect("保存");
    let store = FeishuStore::with_client(FeishuConfig {identity,writable},Some(session),oauth).expect("驱动").into();
    Fixture { store, server, _temp:temp }
}
fn json(data: serde_json::Value) -> String { http(200, &format!("Content-Length: {}\r\nContent-Type: application/json\r\n", data.to_string().len()), &data.to_string()) }
fn ok(data: serde_json::Value) -> String { json(serde_json::json!({"code":0,"data":data})) }
fn http(status: u16, headers: &str, body: &str) -> String { format!("HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}\r\n{body}") }
fn listed(token: &str, name: &str, kind: &str) -> serde_json::Value { serde_json::json!({"token":token,"name":name,"type":kind,"modified_time":"1234567890"}) }
fn empty_list() -> String { ok(serde_json::json!({"files":[],"has_more":false})) }
fn range(range: &str, body: &str) -> String { http(206,&format!("Content-Range: {range}\r\nContent-Length: {}\r\n",body.len()),body) }

/// 不这样会怎样：HTTP 403 的缺 scope 字段先被丢掉；明确拒绝被当不确定上传而无法恢复。
#[tokio::test]
async fn permission_errors_keep_recovery_without_replaying_writes() {
    let missing = serde_json::json!({"code":99991672,"msg":"SECRET-CANARY","error":{"permission_violations":[{"type":"action_scope_required","subject":"drive:drive"}],"helps":[{"url":"https://evil.invalid"}]}});
    let f = fixture(vec![http(403, &format!("Content-Length: {}\r\nContent-Type: application/json\r\n",missing.to_string().len()), &missing.to_string())],false).await;
    let error = f.store.list("").await.expect_err("缺 API 权限");
    let Error::FeishuPermission(issue) = &error else { panic!("应保留恢复信息：{error}"); };
    assert_eq!(issue.kind,super::permissions::PermissionKind::ApplicationScope,"明确 scope 错误不能变资源权限");
    assert!(!issue.to_string().contains("CANARY") && issue.permission_url.as_ref().is_some_and(|u| u.contains("/app/cli_drive_test/auth")),"恢复地址必须绑定用户应用且不回显正文");
    let f = fixture(vec![http(403,"Content-Length: 0\r\n","")],false).await;
    let Error::FeishuPermission(issue) = f.store.read_range("fs:file:f",0,1).await.expect_err("下载拒绝") else { panic!("需资源提示"); };
    assert_eq!(issue.kind,super::permissions::PermissionKind::Resource,"普通下载403不能伪造缺 scope");
    assert!(issue.permission_url.is_none(),"不能建议为资源拒绝扩大 API 权限");
    let f = fixture(vec![empty_list(),http(403, &format!("Content-Length: {}\r\nContent-Type: application/json\r\n",missing.to_string().len()), &missing.to_string())],true).await;
    assert!(matches!(f.store.write("fs:folder:rootfolder","a",b"x").await,Err(Error::FeishuPermission(_))),"明确拒绝不能归不确定结果");
    assert_eq!(f.server.requests.lock().expect("捕获").len(),2,"缺权限不能重试或发分片/完成");
}
/// 不这样会怎样：权限检查悄悄创建测试文件、下载所有文件或误报目录可上传。
#[tokio::test]
async fn permission_check_reads_one_page_and_keeps_resource_boundaries() {
    let f = fixture(vec![empty_list()],true).await;
    let PlaceStore::Feishu(store) = &f.store else { panic!("飞书驱动"); };
    let report = store.permission_report().await.expect("诊断");
    assert_eq!(report.directory_access,"readable","只证明当前目录可列出");
    assert!(report.configured_writable && report.issue.is_none(),"正常scope不得误报缺权限");
    assert!(!report.refresh_granted,"无刷新授权不能伪造");
    let requests = f.server.requests.lock().expect("请求");
    assert_eq!(requests.len(),1,"诊断只请求一页");
    assert!(requests[0].1.starts_with("GET /open-apis/drive/v1/files?") && requests[0].1.contains("page_size=1"),"不能写入或逐文件下载探测");
}

/// 不这样会怎样：只拿第一页、把 shortcut 当文件、或被服务端重复分页拖成无限循环。
#[tokio::test]
async fn listing_handles_paging_and_filters_online_documents() {
    let f = fixture(vec![ok(serde_json::json!({"files":[listed("first","a.txt","file"),listed("online","在线文档","docx"),listed("link","快捷方式","shortcut")],"has_more":true,"next_page_token":"page2"})),
        ok(serde_json::json!({"files":[listed("first","a.txt","file"),listed("sub","子目录","folder")],"has_more":false}))],false).await;
    let entries = f.store.list("").await.expect("全部分页");
    assert_eq!(entries.len(),2,"不能漏下一页或把在线文档当普通文件");
    assert!(entries[0].size.is_none() && entries[1].is_dir,"未知大小不能伪造零字节，也不必先下载全目录");
    {
        let req = f.server.requests.lock().expect("请求");
        assert!(req[0].1.contains("folder_token=rootfolder") && req[1].1.contains("page_token=page2"),"分页参数必须按服务端游标");
        assert!(req.iter().all(|(_,r)| !r.contains("download")),"列目录不能串行探测所有文件大小");
    }
    let f = fixture(vec![ok(serde_json::json!({"files":[],"has_more":true,"next_page_token":"again"})),ok(serde_json::json!({"files":[],"has_more":true,"next_page_token":"again"}))],false).await;
    assert!(f.store.list("").await.is_err(),"重复游标必须拒绝");
}

/// 不这样会怎样：偏移错误、总长变化、截断正文会被保存成可复用的密文缓存。
#[tokio::test]
async fn ranges_validate_offsets_lengths_and_total_size() {
    for bad in [range("bytes 3-4/10","de"),range("bytes 2-5/10","cdef"),range("bytes 2-4/*","cde"),range("bytes 2-4/4","cde"),
        http(206,"Content-Range: bytes 2-4/10\r\nContent-Length: 3\r\nContent-Encoding: gzip\r\n","cde"),
        http(206,"Content-Range: bytes 2-4/10\r\nContent-Length: 4\r\n","cdef"),
        http(206,"Content-Range: bytes 2-4/10\r\nContent-Length: 3\r\n","cd")] {
        let f = fixture(vec![range("bytes 0-0/10","a"),bad],false).await;
        assert!(f.store.read_range("fs:file:f",2,3).await.is_err(),"畸形 Range 不能混进缓存");
    }
    let f = fixture(vec![range("bytes 0-0/10","a"),range("bytes 8-9/10","ij")],false).await;
    assert_eq!(f.store.read_range("fs:file:f",8,20).await.expect("尾部"),b"ij","合法文件尾短读应可用");
    let f = fixture(vec![range("bytes 0-0/10","a"),range("bytes 2-4/11","cde")],false).await;
    assert!(matches!(f.store.read_range("fs:file:f",2,3).await,Err(Error::Conflict)),"总长变化必须失败，不拼接两版文件");
}

/// 不这样会怎样：seek 去扫到非零偏移，带宽/时间随文件大小增长。
#[tokio::test]
async fn ignored_range_is_prefix_only_and_large_offsets_are_not_truncated() {
    let f = fixture(vec![http(200,"Content-Length: 10000000000\r\n","abcdef"),http(200,"Content-Length: 10000000000\r\n","abcdef")],false).await;
    assert!(matches!(f.store.read_range("fs:file:f",2,3).await,Err(Error::Unsupported("feishu_range_ignored"))),"非零忽略 Range 必须立即拒绝");
    let f = fixture(vec![range("bytes 0-0/1099511627776","a"),range("bytes 8589934592-8589934594/1099511627776","xyz")],false).await;
    assert_eq!(f.store.read_range("fs:file:f",8589934592,3).await.expect("大偏移"),b"xyz","u64 偏移不能截到低32位");
    assert!(f.server.requests.lock().expect("请求")[1].1.contains("bytes=8589934592-8589934594"),"请求必须保留完整偏移");
}

/// 不这样会怎样：默认 write_stream 聚全文件、少传一块也提交，或超长源流静默截断。
#[tokio::test]
async fn multipart_stream_checks_length_and_returns_new_token() {
    let f = fixture(vec![empty_list(),ok(serde_json::json!({"upload_id":"upload1","block_size":4194304,"block_num":2})),ok(serde_json::json!({})),ok(serde_json::json!({})),ok(serde_json::json!({"file_token":"newfile"}))],true).await;
    let data:Vec<u8> = (0..4194311).map(|i| b'a'+(i%26) as u8).collect();
    let result = f.store.write_stream("fs:folder:rootfolder","文件.omy",data.len() as u64,Box::new(std::io::Cursor::new(data.clone()))).await.expect("分片上传");
    assert_eq!(result.id,"fs:file:newfile","必须返回服务端分配的新 token");
    {
        let req = f.server.requests.lock().expect("请求");
        assert_eq!(req.len(),5,"预上传/两片/完成，不应整文件 upload_all");
        assert!(req[2].1.contains("name=\"seq\"\r\n\r\n0") && req[3].1.contains("name=\"seq\"\r\n\r\n1"),"分片顺序不能错");
        assert!(req[2].1.len()<4196000 && req[3].1.len()<2000,"单请求不能携带完整大文件");
    }
    for data in [b"a".to_vec(),b"abcd".to_vec()] {
        let f = fixture(vec![empty_list(),ok(serde_json::json!({"upload_id":"upload1","block_size":4194304,"block_num":1})),ok(serde_json::json!({}))],true).await;
        assert!(f.store.write_stream("fs:folder:rootfolder","a",3,Box::new(std::io::Cursor::new(data))).await.is_err(),"流长与声明不一致必须失败");
        assert!(f.server.requests.lock().expect("请求").iter().all(|(_,r)| !r.contains("upload_finish")),"不完整流不能提交文件");
    }
}

/// 不这样会怎样：同名时错误删除别人文件，finish 丢响应时通用重试重复创建文件。
#[tokio::test]
async fn name_conflicts_and_uncertain_finish_do_not_delete_or_retry() {
    let f = fixture(vec![ok(serde_json::json!({"files":[listed("old","a","file")],"has_more":false}))],true).await;
    assert!(matches!(f.store.write("fs:folder:rootfolder","a",b"x").await,Err(Error::Conflict)),"同名不得先删后传");
    assert_eq!(f.server.requests.lock().expect("请求").len(),1,"冲突不得发写入或删除");
    let f = fixture(vec![empty_list(),ok(serde_json::json!({"upload_id":"upload1","block_size":4194304,"block_num":1})),ok(serde_json::json!({})),http(200,"Content-Length: 100\r\n","{")],true).await;
    let err = f.store.write("fs:folder:rootfolder","a",b"x").await.expect_err("不确定");
    assert!(matches!(err,Error::Uncertain(_)) && !err.is_retryable(),"finish 不确定必须停止重试");
    assert!(f.store.child_id("fs:folder:rootfolder","a").is_none(),"不能用名字推测待清理 token");
    assert!(f.server.requests.lock().expect("请求").iter().all(|(_,r)| !r.starts_with("DELETE")),"不能同名清理");
}

/// 不这样会怎样：异步删除仅提交即报成功；只读配置仍能发变更请求。
#[tokio::test]
async fn folder_mutations_wait_for_completion_and_readonly_blocks_writes() {
    let f = fixture(vec![empty_list(),ok(serde_json::json!({"token":"sub"})),ok(serde_json::json!({"task_id":"task1"})),ok(serde_json::json!({"status":"process"})),ok(serde_json::json!({"status":"success"}))],true).await;
    let sub = f.store.create_dir("fs:folder:rootfolder","子目录").await.expect("建目录");
    f.store.delete(&sub.id).await.expect("异步删除");
    assert!(f.server.requests.lock().expect("请求")[2].1.contains("type=folder"),"普通目录删除必须发正确类型");
    let f = fixture(vec![],false).await;
    assert!(matches!(f.store.write("fs:folder:rootfolder","a",b"x").await,Err(Error::Forbidden)),"只读写入必须前置拒绝");
    assert!(f.store.delete("fs:file:a").await.is_err(),"只读不得删除");
    assert!(f.server.requests.lock().expect("请求").is_empty(),"只读不应发送变更请求");
    assert!(!f.store.capabilities().rename && !f.store.capabilities().random_write,"不能承诺无公开协议的改名/原地写");
}

/// 不这样会怎样：CLI 从目录 token 递归拼接的子路径会被误当成一个 token，或重名误选首项。
#[tokio::test]
async fn anchored_paths_and_empty_files_keep_exact_identity() {
    let f = fixture(vec![ok(serde_json::json!({"files":[listed("child","子目录","folder")],"has_more":false})),
        ok(serde_json::json!({"files":[listed("file","空文件","file")],"has_more":false})),
        http(416,"Content-Range: bytes */0\r\nContent-Length: 0\r\n","")],false).await;
    let metadata = f.store.stat("/fs:folder:anchor/子目录/空文件").await.expect("目录 token 相对路径").expect("元数据");
    assert_eq!(metadata.id,"fs:file:file","名称解析必须返回最终 token");
    assert_eq!(metadata.size,Some(0),"零长度是有效文件，不是未知大小");
    assert!(f.server.requests.lock().expect("请求")[0].1.contains("folder_token=anchor"),"不能误从默认根目录查找");
    let f = fixture(vec![ok(serde_json::json!({"files":[listed("a","重名","file"),listed("b","重名","file")],"has_more":false}))],false).await;
    assert!(matches!(f.store.stat("/重名").await,Err(Error::Conflict)),"重名必须要求精确 token");
}

/// 不这样会怎样：mkdir 把 fs:folder 起点作为名字创建到默认根，递归上传落错目录。
#[tokio::test]
async fn mkdir_under_folder_token_creates_only_the_missing_child() {
    let f = fixture(vec![empty_list(),empty_list(),empty_list(),ok(serde_json::json!({"token":"created"}))],true).await;
    crate::ensure_remote_dir(&f.store,"/fs:folder:anchor/子目录").await.expect("目录 token 起点");
    let req = f.server.requests.lock().expect("请求");
    assert!(req.iter().filter(|(_,r)| r.starts_with("GET")).all(|(_,r)| r.contains("folder_token=anchor")),"不能从默认根找 token 名字");
    assert_eq!(req.iter().filter(|(_,r)| r.starts_with("POST")).count(),1,"只能创建缺失子目录");
    assert!(req.last().is_some_and(|(_,r)| r.contains("\"folder_token\":\"anchor\"") && r.contains("子目录")),"创建目标必须是精确父 token");
}

/// 不这样会怎样：等长修改失去强 ETag 后仍拼接不同版本的块。
#[tokio::test]
async fn strong_etag_is_preserved_as_a_read_precondition() {
    let initial = http(206,"Content-Range: bytes 0-0/10\r\nContent-Length: 1\r\nETag: \"version1\"\r\n","a");
    let changed = http(206,"Content-Range: bytes 2-4/10\r\nContent-Length: 3\r\nETag: \"version2\"\r\n","cde");
    let f = fixture(vec![initial,changed],false).await;
    assert!(matches!(f.store.read_range("fs:file:f",2,3).await,Err(Error::Conflict)),"等长版本变化仍必须拒绝");
    assert!(f.server.requests.lock().expect("请求")[1].1.to_lowercase().contains("if-match: \"version1\""),"不能只比对响应而不发送条件");
}

/// 不这样会怎样：等长覆盖重新浏览后仍命中旧头/旧普通文件分块。
#[tokio::test]
async fn refresh_rotates_plain_cache_and_never_reuses_header_cache() {
    let f = fixture(vec![empty_list(),empty_list()],false).await;
    let before = f.store.cache_namespace();
    f.store.list("").await.expect("列表");
    let first = f.store.cache_namespace();
    f.store.list("").await.expect("刷新");
    assert_ne!(before,first,"首列表要建立缓存世代");
    assert_ne!(first,f.store.cache_namespace(),"刷新必须作废旧普通块");
    assert!(!f.store.reuse_header_cache(),"外壳必须透传不复用旧头部的策略");
}
