# 21 · 飞书普通云盘接入

> 状态：共享设备授权、机器保护登录态、普通文件／目录驱动与 GUI／CLI 接线已实现，本地回归通过。用户真实设备授权验收失败（浏览器提示无需授权，omy 原来只报没有权限）；新版GUI与安全日志已捕获 `token_poll / access_denied / HTTP400 / 20096`，尚未完成账号身份读取或访问云盘。网页提示根因仍未确认；本次修复安全诊断，不把验收失败写成生产成功。普通类型选择、自己的应用表单、默认只读和取消返回曾在核验构建时间后检查，不借用宿主工具登录态。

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

## 4. 权限诊断与恢复入口（本次补充）

共享 `feishu::permissions` 使用当前令牌实际 scope，按列目录、下载、上传、建目录、删除区分 API 授权。登录仅接受请求工作模式的实际权限；缺刷新权限仍允许有效期内使用。读取工作模式允许 `drive:drive:readonly` 或已经开通的 `drive:drive`，写入要求 `drive:drive`；当前首次连接按授权前检查结果选择，只有确认开通 `offline_access` 时才附加刷新权限，未使用的 `drive:drive.metadata:readonly` 不请求。

API 响应有界解析先于 HTTP 403 归类；识别官方 `99991672` 的结构化 `action_scope_required` 与 Drive `1061073`，不解析自由文本、不直接打开 `helps` 中的任意 URL。仅从本产品 scope 白名单提取缺项，安全重建 `https://open.feishu.cn/app/<当前AppID>/auth`，附带编码后的权限与本地 QR 矩阵。无明确缺项只给应用权限页，不虚构缺失权限；普通资源拒绝不生成扩权链接。缺权限不自动重试，明确拒绝也不误标为上传结果不确定。

已有位置的 `permission_report` 读取实际授权并只请求一页根目录，不触发写入、不逐文件下载，不声称确认目录编辑权限；已有位置检查不额外申请 `application:application:self_manage`；首次连接另走第6节的授权前检查，查询不到完整后台清单时明确返回unavailable。应用版本审批状态仍未逐项核验，启用状态与具体资源访问不能互相替代。

GUI 在飞书位置行及移动端“更多”提供权限检查；一般 IPC 操作的结构化缺权限统一显示恢复弹窗，授权失败在授权框内显示，不双弹。可打开/复制同一开通链接、查看二维码、重新检查、重新授权。二维码只是链接载体，权限开通/审核仍由开发者和管理员完成。已有位置重授权复用机器加密凭据，不回填 App Secret 到 WebView；保留原账号、根与配置，不同账号拒绝更新。

CLI 新增 `remote feishu check <位置>` / `reauthorize <位置>`。check 完成诊断返回0（不等于全部权限齐全，脚本查issue/checks），连接或认证失败非零。普通缺权限错误为 `FEISHU_PERMISSION_REQUIRED`、退出1，JSON携带公开issue，终端输出链接和四模块安静区二维码；常规文件错误链保留底层类型，不被字符串化吞掉恢复信息。

普通字节读取跨同步 CoreError 的部分路径仍可能只报通用读失败（例如复制过程中源权限被撤回）；未全面重构核心错误协议，此时用该位置“权限检查”获取诊断。检查不会在持续传输中反复申请或重新登录。

本次虚拟桌面恢复后只有桌面，没有历史 Explorer 或 omy 窗口，应用目录也没有可启动的 omy 项；未重复要求用户打开，未绕过启动约束。新增权限弹窗的原生 GUI 烟测未执行，已完成组件和 IPC mock 验证；真实应用后台开通页、手机扫描二维码、管理员审核和生产云盘读写仍未实测。

本次新增权限诊断回归：23项飞书授权/驱动/权限测试，完整workspace test及all-target Clippy通过；新增IPC恢复字段、四模块终端QR和缺权限不可重试断言通过。前端47文件258项测试及typecheck通过，1191 UI/187错误中英键一致，文档站构建通过。一次与原生构建并行的前端回归中，既有ctx-trash动态import超出5秒；不修改断言/超时阈值，单独复跑与完整复跑均通过，保留该时间敏感记录。真实生产验证仍未完成：尚未使用真实自建飞书应用测授权、管理员审核/权限页、手机扫码或云盘读写。组件mock/本地TCP测试不等于生产验证。

## 5. 真实授权失败后的修复

用户实际验收发现“打开授权链接”启动文件管理器；复制到浏览器后页面显示“当前无需开通或授权任何权限”，omy 显示“没有权限”。用户确认页面路径为 `open.feishu.cn/page/scope-authorization`；不保存或重放含 flow_id 的那条授权链接。旧日志未留下本次 OAuth 响应，因此网页提示的真实根因未确认，不能归咎应用没开权限，也不能断言用户手动拒绝。

已确认源码缺陷：Windows 曾直接启动 `explorer.exe <URL>`，spawn 成功不代表浏览器打开；OAuth `access_denied` 曾折叠为通用 Forbidden。Windows 改用仅该平台引入的 `webbrowser 1.2.7` hardened，通过系统浏览器关联直接传完整 HTTP(S) 参数；不开放通用启动 IPC，不改其它文件打开逻辑、系统默认浏览器或 SDK 设置。其它平台行为保持不变，Android 仍提示复制。

共享 `OAuthFailure` 仅存固定 stage/reason、HTTP 状态与飞书数值码。GUI 在授权框显示并在 `feishu-auth` 日志记录安全分类；CLI JSON 返回 `FEISHU_OAUTH_FAILED`、`oauth_diagnostic`、退出1。网络/结构/存储错误只给安全分类，不回显响应自由正文、AppSecret、令牌、账号或授权 URL。申请设备、轮询令牌、读取身份、保存本机位置分阶段；身份接口拒绝不再被云盘 API 的普通403分支误标为文件夹权限。未知原因裁剪为 other，0表示无数值码，不代表成功。取消/过期/拒绝仍终止，不自动重试或扩权。

额外补上官方 `99991679` / `action_privilege_required`：它是用户令牌授权不足，不是应用没开 scope；只接受白名单结构化缺项，保留重新授权入口。原 `99991672` 与普通资源拒绝分流不变。设备授权继续依官方 CLI 的首步 scope 表单、后台轮询，不擅自加网页授权码协议的 prompt、redirect_uri 或回调。

本次诊断验证：26项飞书协议/驱动/权限回归、完整workspace test及all-target Clippy通过；前端47文件260项、typecheck、中英1215UI/188错误键与站点构建通过。默认高并发前端测试既有ctx-trash再次5秒超时，独立938ms与限制2worker完整复跑通过，未改断言或超时。Rust首轮既有8GiB WebDAV尾部测试因C盘临时空间不足失败，换E项目盘独立TEMP后完整复跑通过；只设置子进程TEMP/TMP，没有清理用户文件。新版二进制晚于源码已核验；用户在虚拟桌面亲自授权，真实GUI/日志取得 `token_poll / access_denied / 400 / 20096`。链接点击仍被用户反馈无反应，不能称启动已验证；只读系统关联发现默认Edge及既有主桌面实例，主桌面切换授权超时，实际落点未确认。用户应用可能没申请任何权限，现授权后检查不能覆盖首接入；授权前检查另行补齐，不再盲目重试。

## 6. 首次连接先检查应用（后续纠偏）

用户再次明确应用可能根本没有申请权限；原权限检查依赖成功授权后的用户token，不能覆盖首次接入，此前要求直接重新授权不妥。本次新增共享 `preflight`：按公开 v3 `client_credentials` 获取本应用身份令牌，再GET自身 `application/v6/applications/me`；应用令牌不落盘、不经IPC、不用于用户云盘。完整列表且 `token_types=user` 时按工作模式检查，明确缺项或应用停用阻断用户授权；仅tenant不作为user。缺管理权限、权限列表缺失、身份或状态未分类明确返回unavailable而非空列表或通过。没有主动申请管理权限。

GUI 初次表单只检查，不自动授权；应用Secret进Rust后前端清除，结果由短期10分钟、绑定app/root/name/writable的句柄关联，复查不回填Secret。关闭/全锁/超时清句柄。用户明确后台核对后仅可继续unavailable，不能跳过missing。CLI新增 `app-check` 共用Secret通道，login/reauthorize默认预检查，未知必须显式 `--app-permissions-checked`；app-check退出0不证明ready。自动确认offline_access才申请；未知或未开则仅工作scope，到期重授权。开始前也有仅AppID的受控权限页入口。

链接按钮新增请求中/系统接受但未确认窗口/失败反馈，后端仅记录固定启动结果，不记URL。默认Edge既有实例与PIP跨桌面窗口问题仍未确认，未终止用户浏览器、未更改默认配置，主桌面控制授权超时后不重复接管。浏览器实际打开仍未验收通过，20096具体平台含义与网页提示根因不作猜测。

预检查专项已扩展至28项，授权框11项，前端47文件264项与typecheck、中英1237 UI/190错误键、站点构建通过。复查前已作废旧的通过结果，网络复查失败不能沿旧句柄继续授权。最新构建曾在全部源码mtime之后完成；继续加边界测试后必须重新构建。

首次完整workspace回归复现既有 WebDAV 长度不符临时上传清理失败：真实记录为PUT、DELETE、PROPFIND，响应清理标记false但列表仍有半文件。未改其产品逻辑、测试断言或阈值；独立复跑和随后完整workspace test、all-target Clippy均通过，不把复跑通过当成根因已修复。回收站可还原测试本次较慢但没有跳过，后续通过。新增测试两处 `err().expect()` 被Clippy拒绝，已改 `expect_err()`，最新Clippy/build通过。所有开通页与授权页按钮现都有启动中/接受未验证/失败反馈，并在请求中禁重复点击；最新前端47文件264项整体回归与typecheck、IPC2项、严格Clippy以及GUI/CLI原生构建全部通过。

虚拟桌面旧omy进程路径及新版二进制时间已核对，仅停止旧59632进程；受控启动目录此后没有omy项，无法启动最新原生界面，未用Explorer双击或shell绕过。最新原生授权前查询、真实用户scope和浏览器窗口仍未实测，不能仅凭mock宣布用户应用权限已查明。

## 7. 验证记录

本地真实 TCP 假服务的授权六项测试已通过，覆盖设备表单、公开提示无秘密、pending／slow_down／取消／拒绝／过期、拒绝 DPoP、无刷新令牌、跨 Session 竞争只刷新一次、加密存档、身份串用拒绝、保护密钥丢失不修改旧存档、响应截断后 pending 防重放、错误正文不回显秘密。

本阶段 `cargo test --workspace` 与 `cargo clippy --workspace --all-targets -- -D warnings` 已通过；新增驱动／注册测试覆盖分页过滤、严格 Range、强 ETag、目录 token 子路径、零长度、4 MiB 分片、长度守卫、同名保护、不确定 finish、异步目录删除和缓存世代。前端 typecheck 和 249 项 Vitest 通过；中英翻译键 1165 UI／185 错误一致，文档站真实 build 通过。最新原生 GUI／CLI 构建通过并实读飞书登录 help。

期间一次全工作区回归出现原有 WebDAV 长度失败后临时名残留；增加请求／残留诊断后，独立八轮、整套六轮和后续工作区回归均通过，未弱化断言，根因尚未复现，保留此异常记录，不把重复通过当成根因已修复。

另一轮全回归暴露 Telegram 同账号 session 路径偶发落到不同根目录。根因是便携可写探测使用共享 `.omy-write-probe`，并发打开／删除造成 Windows 共享冲突而误判只读。已改为每次独立、create_new 的探针，只清理自己创建的文件，并加 16 线程 × 40 轮竞争测试与既有文件不变断言；修改后全工作区回归和 Clippy 通过。

原生飞书新增入口、自己的 App ID／App Secret 表单、默认只读、未填凭据不能开始、取消返回已在 Windows 虚拟桌面真实窗口检查。先发现旧构建时间早于导航源码，拒绝验证，重新构建并核对进程路径、启动时间及二进制晚于全部源码后才进行烟测。未输入真实 App Secret、未创建远端测试数据。公私钥 GUI 生成／加解密端到端、真实飞书设备授权和云盘读写仍待验证；本地 TCP 假服务不是生产飞书账号。

## 8. 公共协议依据

- 设备授权实际实现：https://raw.githubusercontent.com/larksuite/cli/main/internal/auth/device_flow.go
- OAuth v3：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/get-user-access-token-v3.md
- 刷新：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/refresh-user-access-token-v3.md
- 用户身份：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/authen-v1/user_info/get.md
- 缺权限恢复：https://open.feishu.cn/document/faq/trouble-shooting/how-to-fix-the-99991672-error?lang=zh-CN
- 应用权限与发布：https://open.feishu.cn/document/server-docs/application-scope/introduction?lang=zh-CN
- 应用后台清单（需额外管理权限，不作为强制诊断依赖）：https://open.feishu.cn/document/server-docs/application-v6/application/get.md
- 应用身份 v3（只做自身应用查询，不当用户权限）：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/tenant_access_token
- 普通云盘索引：https://open.feishu.cn/llms-docs/en-US/llms-docs.txt
