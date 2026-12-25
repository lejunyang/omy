/**
 * omy-gui 前端的核心数据模型（与后端 Tauri 命令返回的 JSON 对应）。
 *
 * 这里放的是**跨多个组件/状态流转共享**的实体形状；只在单个对话框内用一次的
 * 局部载荷暂不建类型（随该模块重构再补），避免一次性铺一大堆没人引用的接口。
 *
 * 迁移现状：state 是 reactive({...}) 无泛型（字段数百个），暂不强推整体类型；
 * 消息时间线（这次 TS 化的重点）与文件条目是最值得先钉住的两条链。
 */

/** 飞书设备授权的公开提示，不含设备秘密或令牌。 */
export interface FeishuLoginStarted {
  handle: string;
  prompt: { verification_uri: string; user_code: string; expires_in: number; interval: number };
}
export interface FeishuLoginRequest {
  appId: string;
  appSecret: string;
  name: string;
  rootFolder: string;
  writable: boolean;
  appPermissionsChecked?: boolean;
  checkHandle?: string;
  placeId?: string;
}
export interface FeishuOAuthDiagnostic {
  stage: 'app_check' | 'device_request' | 'token_poll' | 'account' | 'save' | 'refresh';
  reason: 'no_authorizable_scopes' | 'scope_adaptation_required' | 'app_owner_required' | 'app_review_pending' | 'access_denied' | 'expired_token' | 'cancelled' | 'invalid_grant' | 'invalid_client' | 'invalid_scope' | 'app_unavailable' | 'server_error' | 'unsupported_grant_type' | 'network_error' | 'response_invalid' | 'authentication_failed' | 'request_denied' | 'storage_error' | 'unsupported_token_type' | 'platform_policy' | 'other';
  /** 0 表示没有收到 HTTP 响应或没有服务端数值码，不代表授权成功。 */
  code: number;
  http_status: number;
}
export interface QrMatrix { size: number; modules: boolean[] }
export interface FeishuPermissionIssue {
  kind: 'application_scope' | 'authorization_scope' | 'resource';
  app_id: string;
  required_any: string[];
  permission_url: string | null;
  qr: QrMatrix | null;
  oauth_diagnostic?: FeishuOAuthDiagnostic;
}
export interface FeishuAppPreflight {
  state: 'ready' | 'missing' | 'unavailable';
  reason: string;
  app_id: string;
  requested_scopes: string[];
  enabled_user_scopes: string[];
  refresh_enabled: boolean | null;
  app_status: number | null;
  http_status: number;
  code: number;
  permission_url: string;
  issue: FeishuPermissionIssue | null;
}
export interface FeishuPermissionReport {
  app_id: string;
  root_folder: string;
  configured_writable: boolean;
  granted_scopes: string[];
  checks: { operation: string; granted: boolean; required_any: string[] }[];
  refresh_granted: boolean;
  directory_access: 'not_checked' | 'readable' | 'denied';
  issue: FeishuPermissionIssue | null;
}

/** 文件公钥清单；私钥和私钥信封不跨 IPC 返回。 */
export interface FileKeyInfo {
  id: string;
  name: string;
  public_key: string;
  has_private_key: boolean;
  unlocked: boolean;
}

/** 只承载公开公钥、条目标识、备份路径及短暂输入的备份密码。 */
export interface FileKeyRequest {
  action: 'generate' | 'import_public' | 'import_private' | 'export_private' | 'unlock' | 'lock' | 'remove';
  name?: string;
  id?: string;
  public_key?: string;
  path?: string;
  password?: string;
}

/** 一条 Telegram 消息行（后端 telegram::store::MessageRow 的投影）。
 *  字段大多可空：纯文本消息没有 file_*；没有缩略图/时长/回复时对应字段为 null。 */
export interface MessageRow {
  /** 对话内单调递增的消息号。 */
  message: number;
  /** 消息文本（可能为空串）。 */
  text: string;
  /** UNIX 秒。 */
  date: number;
  /** 是否是当前账号发出的。 */
  outgoing: boolean;
  /** 关联文件在文件视图里的条目 id（形如 tg:<chat>:<msg>）；纯文本为 null。 */
  file_id: string | null;
  file_name: string | null;
  file_size: number | null;
  /** 内嵌 JPEG 缩略图的字节（后端序列化成数字数组）；无则 null。 */
  thumb: number[] | null;
  /** 视频时长（秒）。 */
  duration: number | null;
  /** 这条消息回复的那条消息号；不是回复则 null。 */
  reply_to: number | null;
  /** 带文件时该文件所在分栏 media/file/link/audio/gif；纯文本为 null。 */
  media_tab: string | null;
}

/** remote_messages_around 的返回：以某条为中心的一段消息（新→旧）+ 双向游标。 */
export interface MessageWindow {
  /** 降序（新→旧）的一段消息。 */
  rows: MessageRow[];
  /** 段内最旧一条的消息号（继续向旧翻的 before 游标）。 */
  oldest: number | null;
  /** 段内最新一条的消息号（继续向新翻的 after 游标）。 */
  newest: number | null;
  /** 目标是否真的在段内（已删/超范围为 false）。 */
  found: boolean;
  /** 旧方向是否取满一页（可能还有更旧）。 */
  has_older: boolean;
  /** 新方向是否取满一页（可能还有更新）。 */
  has_newer: boolean;
}

/** 远程（云盘/Telegram）目录条目。文件与目录、明文与加密、虚拟引用都复用它，
 *  所以除 id/name 外大多数字段在特定形态下才有效（见各处 is_* 判据）。 */
export interface RemoteEntry {
  id: string;
  name: string;
  size?: number;
  plaintext_size?: number | null;
  mtime?: number | null;
  is_dir: boolean;
  /** 加密（.omy）条目。 */
  is_encrypted?: boolean;
  /** 已在本会话解锁（real_name 等才有值）。 */
  unlocked?: boolean;
  /** 解密后的真实文件名（仅 unlocked）。 */
  real_name?: string | null;
  /** 后台识别中（边扫边出的骨架）。 */
  probing?: boolean;
  /** 识别失败（网络），整卡可点重试。 */
  probe_failed?: boolean;
  /** Telegram 对话列表行标记（根目录列的是对话不是文件夹）。 */
  is_conversation?: boolean;
  /** 缩略图拉取令牌。 */
  thumb_token?: string | null;
  /** 虚拟远程里的引用条目（指向真实位置的文件）。 */
  is_ref?: boolean;
  source_state?: string | null;
  source_place?: string | null;
  source_dir?: string | null;
  source_file?: string | null;
  /** 源文件所在 Telegram 分栏（真实条目 media_tab；虚拟引用快照 source_media_tab）。 */
  media_tab?: string | null;
  source_media_tab?: string | null;
  [k: string]: unknown;
}

export interface TelegramForwardTarget {
  dir_id: string;
  title: string;
  kind: 'user' | 'group';
}

/** 消息窗口化列表里拍平后的一行：日期组标题或一条消息。 */
export type MessageListItem =
  | { type: 'group'; key: string; label: string }
  | { type: 'msg'; key: string; m: MessageRow };

/** 第三方密码管理器连接状态；不包含任何凭据内容。 */
export interface PasswordManagerStatus {
  provider: 'keepassxc' | 'android_credential_manager';
  installed: boolean;
  running: boolean;
  database_open: boolean;
  associated: boolean;
  database_hash: string | null;
  version: string | null;
  detail: string | null;
}

/** 可以安全进入 WebView 的凭据摘要；真正的 password 只留在 Rust 后端。 */
export interface PasswordManagerCredential {
  id: string;
  name: string;
  login: string;
  group: string;
}

/* ---------------- Telegram 对话高级搜索 ----------------
 * 下面是 telegram_advanced_search / telegram_advanced_batch
 * 两个命令的载荷契约，设计说明见 docs/research/19-telegram-advanced-search.md。
 * 改这里的字段，那份文档与 dev-mock.ts 里的假实现要一起改。 */

/** 可以按「是否包含」过滤的消息媒体种类。与 Telegram 服务端的消息过滤器一一对应，
 *  后端据此尽量下推到 messages.search 的 filter，而不是全部拉回本地再筛。 */
export type TgMediaKind = 'photo' | 'video' | 'gif' | 'audio' | 'voice' | 'file' | 'link';

/** 单个搜索条件。每种都带 negate：true 表示「不满足这一条」才命中。 */
export type TgSearchCondition =
  /** 消息带的媒体属于其中任一种（negate：不属于其中任何一种，纯文本消息也算命中）。 */
  | { kind: 'media'; types: TgMediaKind[]; negate: boolean }
  /** 文件扩展名（小写、不带点）属于其中任一个；没有文件的消息不命中（negate 时命中）。 */
  | { kind: 'ext'; exts: string[]; negate: boolean }
  /** 文件字节数落在 [min, max] 闭区间，任一端为 null 表示不限；没有文件的消息不命中。 */
  | { kind: 'size'; min: number | null; max: number | null; negate: boolean }
  /** 消息正文或媒体说明包含这段文字（不区分大小写）。 */
  | { kind: 'text'; text: string; negate: boolean }
  /** 消息发送时间（Unix 秒）落在 [from, to] 闭区间，任一端为 null 表示不限。
   *  界面按本地时区把所选日期换成当天 00:00:00 与 23:59:59，后端不再做时区换算。 */
  | { kind: 'date'; from: number | null; to: number | null; negate: boolean };

/** 条件组：把若干条件或子组按 match 组合，用来表达「(A 且 B) 或 C」。
 *  negate 作用于整组的结果：negate + all = 不全满足，negate + any = 都不满足。 */
export interface TgSearchGroup {
  kind: 'group';
  match: 'all' | 'any';
  negate: boolean;
  conditions: TgSearchNode[];
}

/** 条件树的节点：叶子条件或子组。 */
export type TgSearchNode = TgSearchCondition | TgSearchGroup;

/** 一次高级搜索的查询，即条件树的根：conditions 按 match 组合，all = 全部满足，
 *  any = 任一满足。根本身不取反——要取反就放进一个子组。界面最多嵌套两层子组。 */
export interface TgAdvancedQuery {
  match: 'all' | 'any';
  conditions: TgSearchNode[];
}

/** 一条命中结果。id 与文件视图的条目 id 同构（tg:<chat>:<msg>），批量动作与
 *  「定位源消息」都靠它对回原条目。 */
export interface TgSearchHit {
  id: string;
  message: number;
  date: number;
  text: string;
  media: TgMediaKind | null;
  file_name: string | null;
  file_size: number | null;
  /** 缩略图令牌，拼 /pthumb/<token>；没有缩略图为 null。 */
  thumb_token: string | null;
}

/** telegram_advanced_search 的一页结果。后端按时间从新到旧扫描历史，
 *  每页返回这一段里命中的条目；cursor 为 null 表示已扫到对话开头。 */
export interface TgSearchPage {
  hits: TgSearchHit[];
  cursor: string | null;
  /** 截至这一页累计扫描过的消息条数，用来给用户显示进度。 */
  scanned: number;
  /** 文字条件是交给 Telegram 搜的。它按词匹配，结果可能不全。 */
  text_by_server: boolean;
}

/** 批量动作的选择范围。
 *  - ids：只对明确勾选的这些条目执行；
 *  - all：对**全部命中**执行，包括还没扫描到的——后端按同一个 query 从头遍历，
 *    跳过 except 里被用户取消勾选的条目。界面上只加载了一部分时也能全选，靠的就是它。 */
export type TgSelection =
  | { mode: 'ids'; ids: string[] }
  | { mode: 'all'; except: string[] };

/** 批量动作种类：永久保留、原生转发、添加到虚拟远程、上传到另一个远程位置。 */
export type TgBatchAction = 'pin' | 'forward' | 'add_virtual' | 'upload_to';

/** 目标与动作必须对应；pin 不带目标。上传模式复用普通远程复制。 */
export type TgBatchTarget =
  | { kind: 'forward'; dir: string }
  | { kind: 'virtual'; place_id: string; folder: string }
  | { kind: 'remote'; place_id: string; dir: string; mode: 'memory' | 'permanent_cache' };

export interface TgPendingBatch {
  place_id: string;
  dir: string;
  query: TgAdvancedQuery;
  selection: TgSelection;
  action: TgBatchAction;
}

/** 启用免密解锁的结果。没覆盖到的文件要逐项告诉用户。 */
export interface DeviceKeyEnrollResult {
  files_changed: number;
  /** 没改成的文件，形如「文件名: 原因」。 */
  failed: string[];
  /** 用着别的密码、没有处理的文件数。 */
  skipped: number;
  /** 可能顶掉了某个文件上的恢复码。 */
  recovery_at_risk: boolean;
}

/** 单个文件的上传结果。 */
export interface UploadOutcome {
  path: string;
  name: string;
  ok: boolean;
  id?: string | null;
  /** 失败原因的错误码，用 `i18n.te` 翻译。 */
  error?: string | null;
  permission_issue?: FeishuPermissionIssue;
}

/** 外部编辑里等用户决定保留哪一份的文件。 */
export interface ExternalConflict {
  id: string;
  name: string;
  place: string;
}
export type ExternalKeep = 'mine' | 'remote' | 'both';
/** 一轮外部编辑同步的结果计数。 */
export interface ExternalSyncSummary {
  checked: number;
  synced: number;
  pending: number;
  conflicts: number;
  failed: number;
}

/** WebDAV 位置的设置，用来预填编辑框。不含密码，只说有没有。 */
export interface WebdavForm {
  name: string;
  url: string;
  username: string;
  vendor: string;
  writable: boolean;
  has_password: boolean;
  /** 存着密码，但系统钥匙串这会儿打不开它。 */
  password_unopened: boolean;
}

export interface WebdavEdit {
  id: string;
  name: string;
  url: string;
  username: string;
  /** null 表示沿用原来的密码。 */
  password: string | null;
  vendor: string;
  writable: boolean;
}

/** 从列表移除过、可以加回来的 Telegram 账号。 */
export interface DetachedAccount {
  id: string;
  name: string;
}
