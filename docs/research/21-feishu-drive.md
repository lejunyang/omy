# 21 · 飞书普通云盘接入

> 状态：共享设备授权、机器保护登录态、普通文件／目录驱动与 GUI／CLI 接线已实现，本地回归通过。原生飞书类型选择、自己的应用表单、默认只读和取消返回已在核验构建时间后检查；尚未使用真实飞书账号授权或读写云盘，不借用宿主工具登录态。

## 1. 确认的范围

- 用户配置自己的 App ID／App Secret，以用户身份授权，仅处理普通文件和文件夹。
- 使用设备授权：展示官方链接和验证码，后台轮询。不开本地回调端口、不要求 redirect_uri、不订阅登录事件。
- 公私钥解密仍由 omy-core 完成；远程层只搬运字节和目录，不另写解密链路。
- 豆包云盘的公共第三方协议未确认，不声明兼容，也不使用运行环境的私有扩展。

## 2. 已实现的授权与保管

`omy-remote::feishu::auth`：设备端点使用用户应用 Basic 认证，v3 token 端点使用 client_id／client_secret 表单；pending 继续等，slow_down 增加五秒，拒绝、过期、取消为终态。授权响应只接受官方 HTTPS 账号域名，公开提示不包含设备秘密或 App Secret。

当前明确实现 Bearer；返回 DPoP 时拒绝，不把它当 Bearer 使用。实际应用若强制 DPoP，需要后续单独支持证明密钥，不能悄悄绕过。

有效期和 scope 以响应为准；无 refresh_token 时仅在当前 access_token 有效期使用，到期重新授权。HTTP 库内部重试与自动重定向均关闭，避免隐式重放或凭据流向未知主机。

`omy-remote::feishu::session`：App Secret、账号和令牌封入机器保护的加密 JSON 文件。配置与位置标识参与路径哈希，系统保护密钥按该文件绝对路径隔离；不同配置／位置不共用首建保护记录。保护密钥失踪时读取失败，不静默重建。

独立 OS 跨进程锁覆盖读取最新存档、网络刷新、原子保存，不长时间持有五秒配置写锁。刷新前先落 pending；成功后原子替换令牌；请求结果或保存不确定时保留 pending 并要求重新授权，不重放可能已消费的一次性 refresh_token。

保护边界与现有凭据保管相同：不能防以当前用户身份运行的恶意进程；直接搬配置或登录态到其它机器不能替代重新授权。

## 3. 普通云盘驱动与两端入口

`FeishuStore` 接入共享 `PlaceStore`，GUI／CLI 共用，不在两端复制协议。普通目录清单完整翻页、token 去重、重复游标失败，仅保留 file/folder；文件大小未知为 None，打开、复制、永久保留按需 stat，任务总量使用探测结果。ID 是 `fs:file:<token>`／`fs:folder:<token>`，名称路径同名必须报冲突；目录 token 可作为相对路径起点。

下载单次最多 32 MiB，u64 偏移防溢出；206 验证 Content-Range 起止／总长与正文长度，拒编码转换及畸形响应；忽略 Range 的 200 仅允许有界前缀读取，非零偏移立即报不支持。存在强 ETag 时发送 If-Match 并拒变化。每次重新浏览换临时缓存世代、不复用旧文件头；永久版本与临时世代分离，完整永久副本优先离线读取。无强版本时等长中途修改无法保证强一致性，永久副本不是实时最新证明。

上传严格消费 4 MiB 分片，只在完整长度与 EOF 验证后 finish，源短／长不提交；同名直接冲突，不通过删旧文件冒充覆盖，不支持原地改名或随机写。finish／响应不确定停止重试，未知 token 不按名称清理。普通文件夹删除轮询异步任务真正成功才完成。进程内同应用／账号共享串行 Gate；未做跨进程 Drive 请求限流协调，不声称跨进程 QPS 保证。

有效能力只按配置与实际授权 scope 收窄。公开权限探测类型不含 folder，因此资源目录编辑权限仍由服务端每次检查；不能宣称已前置验证，403 不重试。服务端下载重定向仍关闭，不声明所有 CDN 实况兼容。

GUI 新增飞书入口、自己的应用字段、公开授权链接／验证码、打开／复制链接、取消及成功收编。App Secret 提交后清输入，不进清单；注册阶段与取消串行，取消若发生在提交已开始之后，会等待该提交结束，不能保证回滚已完成授权；全会话锁定清待授权流程。Android 暂不自动打开浏览器，明确提示复制链接。

CLI `remote feishu login` 只接受环境变量名、文件、stdin 或隐藏输入的 Secret 通道，默认只读；普通 ls/upload/download/copy/mkdir/delete 与现有业务共用。空文件可上传、下载与复制。GUI 普通目录 mkdir/delete 尚无通用按钮；预览和长期传输页不适合 CLI。机器保护登录态与配置共享，GUI 整体保存保留其它进程最新飞书记录，只删除本进程明确移除的 id；移除注册不会删除云端或机器加密存档。

## 4. 验证记录

本地真实 TCP 假服务的授权六项测试已通过，覆盖设备表单、公开提示无秘密、pending／slow_down／取消／拒绝／过期、拒绝 DPoP、无刷新令牌、跨 Session 竞争只刷新一次、加密存档、身份串用拒绝、保护密钥丢失不修改旧存档、响应截断后 pending 防重放、错误正文不回显秘密。

本阶段 `cargo test --workspace` 与 `cargo clippy --workspace --all-targets -- -D warnings` 已通过；新增驱动／注册测试覆盖分页过滤、严格 Range、强 ETag、目录 token 子路径、零长度、4 MiB 分片、长度守卫、同名保护、不确定 finish、异步目录删除和缓存世代。前端 typecheck 和 249 项 Vitest 通过；中英翻译键 1165 UI／185 错误一致，文档站真实 build 通过。最新原生 GUI／CLI 构建通过并实读飞书登录 help。

期间一次全工作区回归出现原有 WebDAV 长度失败后临时名残留；增加请求／残留诊断后，独立八轮、整套六轮和后续工作区回归均通过，未弱化断言，根因尚未复现，保留此异常记录，不把重复通过当成根因已修复。

另一轮全回归暴露 Telegram 同账号 session 路径偶发落到不同根目录。根因是便携可写探测使用共享 `.omy-write-probe`，并发打开／删除造成 Windows 共享冲突而误判只读。已改为每次独立、create_new 的探针，只清理自己创建的文件，并加 16 线程 × 40 轮竞争测试与既有文件不变断言；修改后全工作区回归和 Clippy 通过。

原生飞书新增入口、自己的 App ID／App Secret 表单、默认只读、未填凭据不能开始、取消返回已在 Windows 虚拟桌面真实窗口检查。先发现旧构建时间早于导航源码，拒绝验证，重新构建并核对进程路径、启动时间及二进制晚于全部源码后才进行烟测。未输入真实 App Secret、未创建远端测试数据。公私钥 GUI 生成／加解密端到端、真实飞书设备授权和云盘读写仍待验证；本地 TCP 假服务不是生产飞书账号。

## 5. 公共协议依据

- 设备授权实际实现：https://raw.githubusercontent.com/larksuite/cli/main/internal/auth/device_flow.go
- OAuth v3：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/get-user-access-token-v3.md
- 刷新：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/refresh-user-access-token-v3.md
- 用户身份：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/authen-v1/user_info/get.md
- 普通云盘索引：https://open.feishu.cn/llms-docs/en-US/llms-docs.txt
