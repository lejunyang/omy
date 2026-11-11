# 21 · 飞书普通云盘接入

> 状态：设备授权与加密登录态共享后端已实现；驱动、GUI／CLI 接线仍在实施。本阶段未使用真实飞书账号验证，不借用宿主工具登录态。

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

## 3. 验证记录

本地真实 TCP 假服务的六项测试已通过，覆盖设备表单、公开提示无秘密、pending／slow_down／取消／拒绝／过期、拒绝 DPoP、无刷新令牌、跨 Session 竞争只刷新一次、加密存档、身份串用拒绝、保护密钥丢失不修改旧存档、响应截断后 pending 防重放、错误正文不回显秘密。

本阶段 `cargo test --workspace` 与 `cargo clippy --workspace --all-targets -- -D warnings` 已通过；不将上述本地协议测试称为真实飞书授权。

## 4. 公共协议依据

- 设备授权实际实现：https://raw.githubusercontent.com/larksuite/cli/main/internal/auth/device_flow.go
- OAuth v3：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/get-user-access-token-v3.md
- 刷新：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/authentication-management/access-token/refresh-user-access-token-v3.md
- 用户身份：https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/authen-v1/user_info/get.md
- 普通云盘索引：https://open.feishu.cn/llms-docs/en-US/llms-docs.txt
