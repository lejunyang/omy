# 21 · 飞书普通云盘接入

> 当前状态：普通云盘驱动、自己的应用设备授权和权限恢复已接线。最新首接入修复正在做完整回归和原生验收；生产账号授权及云盘读写尚未验收成功。

## 1. 范围与当前接入流程

- 配置用户自己的 App ID / App Secret，使用该应用的用户身份授权。
- 只处理普通文件、文件夹；在线文档与快捷方式过滤掉。豆包云盘的公开第三方协议尚未确认。
- 初次连接依次为：填写应用 → 检查应用权限 → 开通缺项或生成授权链接 → 在飞书确认 → 后台轮询拿到用户令牌 → 注册位置。
- 设备授权无需 redirect_uri、本地回调端口或登录事件订阅。GUI 与 CLI 复用 `omy-remote`；加解密复用 `omy-core`。

## 2. 首次检查失败的实际证据与处理

真实日志记录两次失败：

- `token_poll / access_denied / HTTP400 / 20096`：用户授权未获批准，未继续读取账号或访问云盘。
- `app_check / invalid_scope / HTTP400 / 21001`：发生在获取应用身份令牌，后续自身应用权限查询未执行。现有公开新版错误表未解释21001，未把它写成“应用无云盘权限”。

新版以 `accounts.feishu.cn/oauth/v3/token` 的 `client_credentials` 为首选，省略scope、使用单一 `client_secret_post` 认证。仅当这一阶段收到 **invalid_scope + HTTP400 + 21001** 时，调用一次公开历史接口 `open-apis/auth/v3/tenant_access_token/internal`，JSON只含用户输入的app_id/app_secret；按返回expire验证有效期。其它错误直接保留，用户设备授权与刷新没有兼容重放。

应用令牌只用于 `GET application/v6/applications/me`，不落盘、不进IPC、不用于用户云盘。完整清单按 `token_types=user` 过滤，检查本模式的完整操作级scope组合。报告保留missing状态，但缺scope允许用户主动生成设备链接，由飞书页面开通并授权；停用状态0/2仍阻断。查询需要管理权限，返回99991672/210508、缺清单或身份分类时使用unavailable，界面显示“凭据已验证，清单暂不可查询”，不要求人工声明。offline_access仅在查询确认后附加，未知时使用短期登录。

GUI检查凭据在Rust短期句柄内保留10分钟，绑定app/root/name/writable/原账号；复查取走旧句柄，关闭、超时或全锁清除。检查失败不能复用旧结果，App Secret提交后清空前端。CLI `app-check`使用原秘密输入通道；`login`/`reauthorize`共享检查策略，旧 `--app-permissions-checked`仅隐藏兼容。

## 3. 带授权范围链接的实现

公开官方CLI的设备流程在首步表单发送 `client_id` 和空格分隔的 `scope`，Basic使用同一个用户应用的凭据。服务端返回 `verification_uri_complete`（缺失时使用verification_uri），随后按device_code轮询token。这就是无回调授权链接的公开实现，omy按同一协议发送工作范围，使用返回链接原文。

“开通所需权限”仍由当前AppID重建 `https://open.feishu.cn/app/<AppID>/auth?q=<编码scope>&op_from=openapi`，供显式查看后台配置；首次接入的主路径是**设备页直接开通并授权**，无需先手工寻找权限。设备首步或轮询返回invalid_scope时保留本次完整请求范围，链接与二维码使用同一范围。普通资源拒绝只提示分享权限。

本轮读取飞书公开页面 `app-8424c6f6.js` 确认：新版scope-authorization从设备flow读取请求范围，按用户身份分类；history/not_in_all_scopes不进入可开通清单，过滤后无可显示项时展示“当前无需开通或授权任何权限”，并主动完成Rejected。非历史权限可由页面加入用户权限、必要时提交版本，再完成设备授权。页面内部接口仅作为此UI逻辑的证据，产品不调用私有接口。

因此新设备请求不再使用旧 `drive:drive` / `drive:drive:readonly` umbrella。只读请求 `space:document:retrieve drive:file:download`；可写再附加 `drive:file:upload space:folder:create space:document:delete drive:drive.metadata:readonly`（最后一项用于根目录上传前获取根token）。这是公开API声明的操作范围，旧登录态已经授予的umbrella仍按各接口规则兼容。需通过新设备页实测确认当前应用不再落入历史权限空页。

开通页中点击“批量开通”，需审核时提交应用版本。未找到普通自建应用仅凭App Secret自动批准自身scope的公开接口；不改用宿主应用、默认账号或创建另一个应用。网页授权码流程支持scope，但要求注册redirect_uri；没有混入本产品设备协议。

## 4. 链接打开与简洁反馈

Windows改为限定依赖 `opener 0.9.0` 的 `open`，HTTPS原文交给 `ShellExecuteW / SW_SHOW`。不启动Explorer，不拼接shell命令，不读取BROWSER。两条IPC共用 `spawn_blocking`，界面等待时禁重复点击，显示“正在打开浏览器”；完成后不显示长篇成功说明，失败提供复制入口。

所有平台共用官方HTTPS边界：仅accounts.feishu.cn/open.feishu.cn、无用户名密码、443、长度上限，拒控制字符、引号、本地路径及自定义协议。macOS使用 `open`，Linux使用 `xdg-open`，后台等待命令退出并检查状态。Android保留复制链接，未新增原生Intent接线。

授权框只显示失败步骤、简短原因和非零错误码，删除“不能判断 / 不等于 / 不代表”段落。日志和CLI JSON保留stage/reason/HTTP/code，秘密与服务端自由正文不输出。若token响应提供官方页面固定的 `status_message`，仅按白名单映射为空范围、权限适配、非所有者、待审四类；未知消息保持access_denied，20096本身不猜具体原因。没有改变默认浏览器、SDK配置或用户浏览器进程。

## 5. 授权、存档与普通云盘实现

设备请求使用Basic、v3 token使用表单；pending等待、slow_down加5秒，取消/拒绝/过期为终态。只接Bearer；DPoP明确暂不支持。实际有效期与scope以响应为准；HTTP内部重试、自动重定向与解压关闭，有界JSON。

`session`将App Secret、账号和令牌机器加密保存，按app/account/root/config隔离。跨进程OS锁覆盖读取最新状态、刷新与原子保存。刷新先保存pending，请求或存档结果不确定时要求重新授权，避免重放一次性refresh_token。机器保护失踪时失败，不静默重建。已有位置重新授权保持原账号、根目录和读写配置；换账号拒绝保存。

`FeishuStore`复用PlaceStore，目录完整翻页、token去重、重复游标拒绝，只返回file/folder；size未知按需stat，名称重复报Conflict，精确ID为 `fs:file:<token>` / `fs:folder:<token>`。

下载单次最多32MiB；206严格检查Content-Range、总长和正文长度，拒编码转换；200仅允许有界读取文件开头，非零偏移拒绝。强ETag时使用If-Match。刷新浏览切临时缓存世代；永久副本可离线读。无强版本的等长修改与永久副本实时更新未提供强一致保证，CDN重定向暂关闭。

上传4MiB分片、有界背压，完整长度与EOF验证后finish。同名冲突，不通过删除旧文件代替覆盖，不支持随机写或原地改名。finish结果不确定不自动重试；目录删除等待服务端异步任务。进程内Gate串行，未实现跨进程Drive限流。

现有位置权限检查使用实际用户token按列目录、下载、上传、建目录、删除分别检查scope，只读取一页根目录，不创建测试文件。GUI已接浏览/上传/复制/缓存，普通mkdir/delete尚无通用按钮；CLI已有。跨同步核心的部分字节错误仍可能只有通用读取失败，需用位置权限检查进一步诊断。

## 6. 验证记录

2026-11-20 结论：21001 是飞书平台访问控制策略拒绝（Access denied by access control / platform policy），兼容到旧 `tenant_access_token/internal` 后同样返回 HTTP200 + 21001。用户应用属于「豆包账号」，与 larksuite/cli #2815、#2902，openclaw-lark #639 的报告一致：2026-10-13 起豆包账号下的应用令牌签发、刷新和用户授权均被拒，官方无公开答复，社区报告改用企业账号重建应用可用。omy 现将 21001 统一归为 `platform_policy` 并直接说明原因与出路，不再归入 other。

2026-11-19 真实复现：同一 21001 以 `HTTP200`、无 error 字段的形态出现（日志 `app_check / other / 200 / 21001`），原来只匹配 `HTTP400 + invalid_scope` 的兼容条件没有命中，接入在第一步失败。现改为只认数值码 21001（排除 5xx）；清单接口自身的未知错误码降为 `Unavailable / app_info_rejected`，不再硬失败。日志无法区分 21001 来自令牌还是清单接口，两条路径都已兜住。

旧scope版本真实验收：应用凭据检查已越过21001，返回management_scope_required，未取得完整用户scope清单；用户再次打开设备页仍是空权限提示，轮询再次 `token_poll/access_denied/400/20096`，尚无用户token、账号读取或位置注册。Windows打开按钮未在PIP显示浏览器，既有Edge位于主桌面，尚未核到对应新tab。

本轮最终GUI二进制mtime为2026-11-13 19:12:31 UTC、42626048字节；启动前检查GUI/remote/前端全部源码无更新晚于二进制。旧PID67320已核路径关闭，新PID62792来自target/debug，PIP真实打开新版表单，已看见操作级权限短文案。本人凭据输入接管被跳过，停止该授权分支；未生成新flow、未访问账号或云盘。新操作级scope是否解决当前应用空权限页仍待真实验收，不能记为已修通生产授权。

本轮细分scope修复：远程库356项单元测试、34项最终飞书专项、3项GUI授权IPC、2项CLI飞书专项、严格workspace/all-target Clippy、GUI/CLI构建通过；全前端47文件271项通过，最终25项授权组件/IPC及typecheck通过，中英文1237 UI/190错误键一致；站点最后13.71秒构建通过。新增测试曾使用expect_err要求秘密Tokens实现Debug，已改模式匹配，未放宽秘密类型。主桌面接管再次超时，继续PIP，尚未新设备页验收。

上一版全workspace被旧WebDAV `failed_stream_length_keeps_source_and_cleans_temporary_upload` 阻断，独立复跑也失败，未改产品或弱化断言。8GiB实写测试TEMP在E盘，用户文件未清理；回收站测试耗时但未跳过。本轮不把专项成功记为全workspace通过。

公私钥GUI完整端到端、生产飞书授权、刷新和云盘读写、手机扫描开通二维码与管理员审核均尚未验收。已完成普通类型表单、默认只读和取消的原生烟测。

## 7. 公共依据

- 设备流程源码：https://raw.githubusercontent.com/larksuite/cli/main/internal/auth/device_flow.go
- 官方CLI应用scope查询：https://raw.githubusercontent.com/larksuite/cli/main/cmd/auth/scopes.go
- 新版应用令牌：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/tenant_access_token
- 历史自建应用令牌：https://open.feishu.cn/document/server-docs/authentication-management/access-token/tenant_access_token_internal.md
- 应用信息及管理scope：https://open.feishu.cn/document/server-docs/application-v6/application/get.md
- 带scope开通入口：https://open.feishu.cn/document/faq/trouble-shooting/how-to-fix-the-99991672-error?lang=zh-CN
- 应用权限/发布：https://open.feishu.cn/document/server-docs/application-scope/introduction?lang=zh-CN
- 网页授权码：https://open.feishu.cn/document/authentication-management/access-token/obtain-oauth-code.md
- 用户令牌：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/get-user-access-token-v3.md
- 刷新：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/refresh-user-access-token-v3.md
- 用户身份：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/authen-v1/user_info/get.md
- 飞书公开授权页逻辑：https://lf-package-cn.feishucdn.com/obj/feishu-static/lark/open/pages/js/app-8424c6f6.js
- 官方CLI细分scope策略：https://raw.githubusercontent.com/larksuite/cli/main/internal/registry/scope_hint.go
- 列目录scope：https://open.feishu.cn/document/server-docs/docs/drive-v1/folder/list.md
- 下载scope：https://open.feishu.cn/document/server-docs/docs/drive-v1/download/download.md
- 上传scope：https://open.feishu.cn/document/server-docs/docs/drive-v1/upload/multipart-upload-file-/upload_prepare.md
- 根token接口：https://open.feishu.cn/document/server-docs/docs/drive-v1/folder/get-root-folder-meta.md
- 云盘索引：https://open.feishu.cn/llms-docs/en-US/llms-docs.txt
