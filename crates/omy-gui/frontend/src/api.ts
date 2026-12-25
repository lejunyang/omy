/** 与 Rust 后端的全部通信。
 *
 * # 为什么改用官方包
 *
 * 之前手写了一个 `invoke`，直接读 `window.__TAURI_INTERNALS__`。
 * 那是没有构建步骤时的无奈之举——引包需要 npm。现在有了打包步骤，
 * 用官方 `@tauri-apps/api` 更稳：Tauri 升级时注入形态若有变化，
 * 由包自己适配，不需要我们跟着改兼容分支。
 *
 * # 错误约定
 *
 * 后端只返回错误**码**不返回文案（见 `commands.rs`），
 * 由前端按当前语言翻译。所以这里原样抛出，翻译在调用处用
 * `i18n.te(e.code)` 完成。
 */

import { invoke as tauriInvoke } from '@tauri-apps/api/core';
import { permissionDialog, permissionIssueFrom } from './feishu-permissions';
/** 普通操作的权限错误统一弹恢复入口；授权弹窗和诊断命令由自身显示，避免双弹窗。 */
async function invoke<T = unknown>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    const result = await tauriInvoke<T>(command, args);
    // 批量上传返回逐项结果而非 Err；缺权限同样要有恢复入口，保留已成功项。
    if (command === 'remote_upload' && Array.isArray(result)) {
      const issue = result.find((item: { permission_issue?: FeishuPermissionIssue }) => item.permission_issue)?.permission_issue;
      if (issue) permissionDialog.value = { issue, placeId: typeof args?.placeId === 'string' ? args.placeId : undefined };
    }
    return result;
  }
  catch (e) {
    const issue = permissionIssueFrom(e);
    if (issue && !command.startsWith('feishu_')) {
      const placeId = typeof args?.placeId === 'string' ? args.placeId : undefined;
      permissionDialog.value = { issue, placeId };
    }
    throw e;
  }
}
import { listen } from '@tauri-apps/api/event';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import type {
  DetachedAccount,
  DeviceKeyEnrollResult,
  ExternalConflict,
  ExternalKeep,
  ExternalSyncSummary,
  UploadOutcome,
  FeishuAppPreflight,
  FeishuLoginRequest,
  FeishuPermissionReport,
  FeishuPermissionIssue,
  FeishuLoginStarted,
  FileKeyInfo,
  FileKeyRequest,
  PasswordManagerCredential,
  PasswordManagerStatus,
  TgAdvancedQuery,
  TgBatchAction,
  TgBatchTarget,
  TgSearchPage,
  TgSelection,
  WebdavEdit,
  WebdavForm,
} from './types';

/** 从后端错误里取出错误码。
 *
 * Tauri 把 `Err(E)` 序列化后传过来，形态取决于 E 的 Serialize 实现。
 * 这里统一成字符串码，取不到时返回 undefined 让调用方走兜底文案。
 */
export function errCode(e) {
  if (typeof e === 'string') return e;
  if (e && typeof e === 'object' && typeof e.code === 'string') return e.code;
  return undefined;
}

/* ---------------- 文件浏览（不需要密码） ---------------- */

/** 列出一个目录的内容。目录 + 普通文件 + 加密文件，一次一层。 */
export const browseDirectory = (dir: any): Promise<any> => invoke('browse_directory', { dir });
/** 目录里改了后缀的加密文件路径；列目录本身只按 `.omy` 后缀识别，这一步在后台补上。 */
export const probeDisguised = (dir: string): Promise<string[]> => invoke('probe_disguised', { dir });

/** 侧栏的起点：常用目录与磁盘根。 */
export const listPlaces = (): Promise<any> => invoke('list_places');

/** 上一级目录。已在根时返回 null。 */
export const parentOf = (path: any): Promise<any> => invoke('parent_of', { path });

/** 系统文件拖进窗口的事件。`type` 为 enter / over / drop / leave，drop 时带 `paths`。 */
export type FileDropEvent = { type: string; paths?: string[] };

/** 订阅文件拖放。没有 Tauri webview（浏览器预览）时返回空操作。 */
export async function onFileDrop(handler: (ev: FileDropEvent) => void): Promise<() => void> {
  try {
    return await getCurrentWebview().onDragDropEvent((e) => handler(e.payload as FileDropEvent));
  } catch {
    return () => {};
  }
}

/* ---------------- 存储权限（安卓） ---------------- */

/** 查询存储访问权限状态。
 *
 * 返回 `{ granted, mode }`。非安卓平台恒为
 * `{ granted: true, mode: 'not-applicable' }`——桌面端进程本来就能
 * 读写文件系统，前端不必为此分叉。
 */
export const storageAccess = (): Promise<any> => invoke('storage_access');

/** 申请存储访问权限。
 *
 * 安卓 API 30+ 会跳到系统设置页，这个 Promise 要等到用户从设置页
 * 返回才 resolve，可能是几十秒。返回的状态是重新实查的结果。
 */
export const requestStorageAccess = (): Promise<any> => invoke('request_storage_access');

/** 探测单个文件是不是加密文件、当前会话能否打开。 */
export const probeOne = (path: any): Promise<any> => invoke('probe_one', { path });

/* ---------------- 视频处理（加密之前） ---------------- */

/** 查这台机器上 FFmpeg 的实际能力。
 *
 * 返回 `{ video_encoders, audio_encoders, muxers, has_ffmpeg, has_ffprobe, version }`。
 *
 * **不要把结果写死或缓存到下次启动**：内置的那份 FFmpeg 没有任何视频
 * 编码器，但用户随时可以换成完整版（`OMY_FFMPEG` 优先级最高）。
 * `refresh` 为真时绕过后端缓存重新探测，供「我换了 FFmpeg」的场景。
 */
export const videoCapabilities = (refresh: any = false): Promise<any> => invoke('video_capabilities', { refresh });

/** 探测一个未加密的本地视频，取容器 / 编码 / 分辨率 / 时长 / 播放分级。
 *
 * 传 token 而不是路径：路径会让任何注入的脚本都能读任意文件。
 */
export const videoInfo = (token: any): Promise<any> => invoke('video_info', { token });

/** 转封装或压缩一个视频，产出磁盘上的中间文件。
 *
 * `req` 形如 `{ token, container, faststart, encode }`，`encode` 为 null
 * 时只转封装（`-c copy`，秒级完成、零画质损失）。
 *
 * 产物是 `.omytmp-` 前缀的明文中间文件。加密成功、锁定、退出时后端会删，
 * 放弃不用时由调用方调 `discardConverted`。
 */
export const convertVideo = (req: any): Promise<any> => invoke('convert_video', { req });

/** 删除转换产生的中间文件；传 null 则中止正在进行的转换。
 *
 * 后端只删它自己登记过的转换产物，所以这个接口不能被用来删任意文件。
 */
export const discardConverted = (token: string | null): Promise<void> =>
  invoke('discard_converted', { token });

/* ---------------- 加密 ---------------- */

/** 加密一批路径。成功后密码会自动进入会话。 */
export const encryptPaths = (req: any): Promise<any> => invoke('encrypt_paths', { req });

/** 事件名必须与后端 `ENCRYPT_PROGRESS_EVENT` 完全一致。
 *
 * 写错一个字母不会有任何报错，只会表现成「进度条永远不动」，
 * 所以两边都用常量，并在此注明出处。
 */
export const ENCRYPT_PROGRESS_EVENT = 'encrypt://progress';

/** 订阅加密进度，返回取消订阅的函数。
 *
 * 载荷形如 `{ index, total_files, name, done, total }`。
 * `done` / `total` 都是**明文**字节：压缩后密文大小与明文脱节，
 * 按密文报会让进度条走得莫名其妙。
 */
export const onEncryptProgress = (handler: (payload: any) => void): Promise<() => void> =>
  listen(ENCRYPT_PROGRESS_EVENT, (e) => handler(e.payload));

/* ---------------- 还原（解密到磁盘） ---------------- */

/** 把选中的加密文件还原到磁盘。
 *
 * `req` 形如 `{ ids, target_dir, overwrite }`：
 * - `ids` 是已登记文件的 id，不是路径——后端要靠 id 查会话里的凭据
 * - `target_dir` 传 null 表示还原到加密文件所在目录
 * - `overwrite` 默认 false，同名已存在时报 `target_exists`
 */
export const decryptPaths = (req: any): Promise<any> => invoke('decrypt_paths', { req });

/** 事件名必须与后端 `DECRYPT_PROGRESS_EVENT` 完全一致。理由同上。
 *
 * 与加密用不同的名字：两者可能先后发生，共用一个会让进度条
 * 分不清当前该显示「加密中」还是「还原中」。
 */
export const DECRYPT_PROGRESS_EVENT = 'decrypt://progress';

/** 订阅还原进度，返回取消订阅的函数。载荷字段与加密进度一致。 */
export const onDecryptProgress = (handler: (payload: any) => void): Promise<() => void> =>
  listen(DECRYPT_PROGRESS_EVENT, (e) => handler(e.payload));

/* ---------------- 公钥／私钥 ---------------- */
export const fileKeyList = (): Promise<FileKeyInfo[]> => invoke('file_key_list');
export const fileKeyManage = (req: FileKeyRequest): Promise<FileKeyInfo | null> => invoke('file_key_manage', { req });
export const fileKeyPickBackup = (save: boolean, title: string): Promise<string | null> => invoke('file_key_pick_backup', { save, title });
export const fileKeyAccess = (path: string, write = false, publicKeys: string[] = []): Promise<string[]> =>
  invoke('file_key_access', { req: { path, public_keys: publicKeys }, write });

/* ---------------- 密码管理 ---------------- */

/** 给一个已加密文件增删改密码。
 *
 * `action` 取 `add` / `change` / `remove`。注意三者的语义都是「重新声明
 * 这个文件的密码集合」而不是「操作某一个 slot」——格式上无法探测哪个
 * slot 是空的，详见后端 `keymgmt.rs`。`remove` 不传 `next`（传了会报错）。
 *
 * 只改文件头，载荷一个字节都不动，所以再大的文件也是毫秒级。
 */
export const manageKey = (req: any): Promise<any> => invoke('manage_key', { req });

/**
 * 读取一个文件的槽位清单。
 *
 * 要密码：槽位目录是加密的。可否认模式下返回 managed=false 与空清单，
 * 那不是「读取失败」，是设计如此——界面据此显示说明而非清单。
 */
export const listSlots = (path: any, password: any): Promise<any> => invoke('list_slots', { req: { path, password } });

/**
 * 这个位置能不能用 Windows Hello 免密解锁。
 *
 * 不会弹 Hello——用户只是打开界面，为此弹指纹很突兀。代价是它只回答
 * 「密文在不在」，不保证还解得开（清除 TPM 之后仍报 true）。
 */
export const deviceKeyStatus = (dir: any): Promise<any> => invoke('device_key_status', { dir });

/** 用设备密钥解锁。会弹 Hello。 */
export const deviceKeyUnlock = (dir: any): Promise<any> => invoke('device_key_unlock', { dir });

/** 给这个位置启用免密解锁。需要先验一次密码，之后会弹 Hello。 */
export const deviceKeyEnroll = (path: string, password: string): Promise<DeviceKeyEnrollResult> =>
  invoke('device_key_enroll', { path, password });

/** 关闭免密解锁。只清这台机器上保管的密钥，文件不动。 */
export const deviceKeyForget = (dir: any): Promise<any> => invoke('device_key_forget', { dir });

/* ---------------- 第三方密码管理器 ---------------- */

/** 查询 KeePassXC / 系统 Credential Manager 状态，不会返回秘密。 */
export const passwordManagerStatus = (): Promise<PasswordManagerStatus> =>
  invoke('password_manager_status');

/** 首次把当前 KeePassXC 数据库与 omy 关联；KeePassXC 会弹出确认。 */
export const passwordManagerConnect = (): Promise<PasswordManagerStatus> =>
  invoke('password_manager_connect');

/** 查询同步密钥。返回的只有摘要，密码保留在 Rust 后端短期缓存。 */
export const passwordManagerList = (): Promise<PasswordManagerCredential[]> =>
  invoke('password_manager_list');

/** 生成 256-bit 同步密钥并保存，返回可选摘要。 */
export const passwordManagerGenerate = (label: string): Promise<PasswordManagerCredential> =>
  invoke('password_manager_generate', { label });

/** 用摘要 id 对应的后端秘密直接解锁，不把密码送进 WebView。 */
export const passwordManagerUnlock = (dir: string, credentialId: string): Promise<any> =>
  invoke('password_manager_unlock', { dir, credentialId });

/** 关闭选择器或锁定时清除后端候选密码。 */
export const passwordManagerClear = (): Promise<void> => invoke('password_manager_clear');

/** 忘记当前 KDBX 的 omy 关联，不删除其中的密码条目。 */
export const passwordManagerForget = (): Promise<void> => invoke('password_manager_forget');

/**
 * 只重试上次失败的那些文件。
 *
 * `paths` 取自 `tree_partial` 错误里的 `paths`（完整路径，不是展示用的短名）。
 * `current` 要填**原来的**密码：失败的文件没被改写，还是旧密码——填新密码
 * 会得到 wrong_password。
 *
 * 不重跑整个操作，是因为重跑会拿旧密码去开已经改好的文件，产生一堆假失败。
 */
export const retryKeyFiles = (req: any): Promise<any> => invoke('retry_key_files', { req });

/**
 * 生成恢复码并挂到文件上。
 *
 * 返回的 26 个词**只用于当场显示**：不得写进 localStorage、不得留在任何
 * 超出对话框生命周期的状态里。我们后端不保存它的明文，用户错过就得重新
 * 生成一份（旧的随之作废）。
 */
export const generateRecovery = (req: any): Promise<any> => invoke('generate_recovery', { req });

/**
 * 用恢复码打开文件并设置新密码。
 *
 * 失败时错误码区分得很细：`bad_recovery_code` 的 params.detail 里带着
 * 「第 7 个词『acadmic』不在词表中，是不是『academic』？」这样的原文，
 * 而 `recovery_mismatch` 表示码本身没抄错、只是不属于这个文件。
 * 这两种处境的处置方式相反，界面不能压成同一句话。
 */
export const restoreWithRecovery = (req: any): Promise<any> => invoke('restore_with_recovery', { req });

/* ---------------- 会话 ---------------- */

/** 探测目录里有哪些 vault（每个有独立的 salt）。 */
export const vaultParamsOf = (dir: any): Promise<any> => invoke('vault_params_of', { dir });

/** 用一组 vault 参数派生密钥并解锁。 */
export const unlock = (label: any, password: any, vaults: any): Promise<any> => invoke('unlock', { label, password, vaults });

/** 取远程位置当前目录里所有加密文件的 vault 参数。
 *
 * 远程没有本地目录可探测，所以不能走 `unlockDirectory`——
 * 那条路径要求 `state.cwd`，在远程位置里它是空的。
 */
export const remotePlaceVaults = (placeId: any, dir: any): Promise<any> => invoke('remote_place_vaults', { placeId, dir });

/** 对一个目录直接试密码：探测 vault + 派生，一步到位。 */
export const unlockDirectory = (dir: any, password: any): Promise<any> => invoke('unlock_directory', { dir, password });

/** 锁定。后端会清空文件列表与会话密钥。 */
export const lock = (): Promise<any> => invoke('lock');

/** 后端锁定完成后发出的事件，名字必须与 `commands::SESSION_LOCKED_EVENT` 一致。
 *
 * 锁定不一定由前端发起（自动锁定、其它入口），界面靠它统一清掉已解密的内容。 */
export const SESSION_LOCKED_EVENT = 'session://locked';

/** 订阅「会话已锁定」，返回取消订阅的函数。 */
export const onSessionLocked = (handler: () => void): Promise<() => void> =>
  listen(SESSION_LOCKED_EVENT, () => handler());

/** 当前是否已解锁。 */
export const isUnlocked = (): Promise<any> => invoke('is_unlocked');

/** 已装载的凭据数量。 */
export const credentialCount = (): Promise<any> => invoke('credential_count');

/* ---------------- 常规文件操作 ---------------- */

/** 删除文件或目录。`toTrash` 为 true 进系统回收站。 */
export const deletePaths = (paths: any, toTrash: any = true): Promise<any> => invoke('delete_paths', { req: { paths, to_trash: toTrash } });

/** 重命名。返回新的完整路径。 */
export const renamePath = (path: any, name: any): Promise<any> => invoke('rename_path', { req: { path, name } });

/** 在 parent 下新建文件夹。返回新目录的完整路径。 */
export const createFolder = (parent: any, name: any): Promise<any> => invoke('create_folder', { req: { parent, name } });

/* ---------------- 文件 ---------------- */

/** 扫描目录，返回文件列表（含锁定项）。 */
export const scanDirectory = (dir: any, recursive: any = true): Promise<any> => invoke('scan_directory', { dir, recursive });

/** 取当前列表。 */
export const listFiles = (): Promise<any> => invoke('list_files');

/** 补齐单个文件的媒体元信息。 */
/** 列出目录容器里的条目。文件必须已解锁。 */
export const listContainer = (id: any): Promise<any> => invoke("list_container", { id });

export const enrichFile = (id: any): Promise<any> => invoke('enrich_file', { id });

/** 已扫描过的根目录。 */
export const listRoots = (): Promise<any> => invoke('list_roots');

/* ---------------- 环境 ---------------- */

/** 自定义协议的 URL 前缀。各平台形式不同，必须问后端。 */
export const streamBase = (): Promise<any> => invoke('stream_base');

/** 系统语言。 */
export const getLanguage = (): Promise<any> => invoke('get_language');

/** 告知后端当前语言（影响后端产生的文案，如原生对话框标题）。 */
export const setLanguage = (lang: any): Promise<any> => invoke('set_language', { lang });

/* ---------------- 原生对话框 ---------------- */

/** 弹出目录选择器。用户取消时返回 null。 */
export const pickFolder = (title: any): Promise<any> => invoke('pick_folder', { title });

/** 弹出文件选择器。用户取消时返回 null。 */
export const pickFiles = (title: any): Promise<any> => invoke('pick_files', { title });

/* ---------------- 设备库 ---------------- */

/** 设备库状态。未打开时也能问——界面据此决定显示「设置」还是「输入」密码。 */
export const deviceStatus = (): Promise<any> => invoke('device_status');

/** 打开或创建设备库。首次调用会创建本机身份。 */
export const openDeviceStore = (password: any): Promise<any> => invoke('open_device_store', { password });

/** 关闭设备库，抹掉内存里的身份。 */
export const closeDeviceStore = (): Promise<any> => invoke('close_device_store');

/** 已配对设备列表。 */
export const pairedDevices = (): Promise<any> => invoke('paired_devices');

/** 改本机设备名。这个名字会广播到局域网。 */
export const renameDevice = (name: any): Promise<any> => invoke('rename_device', { name });

/** 吊销一台设备。对方**下次连接**才会被拒绝。 */
export const revokeDevice = (fingerprint: any): Promise<any> => invoke('revoke_device', { fingerprint });

/* ---------------- 局域网 ---------------- */

/** 搜索局域网设备。 */
export const discoverDevices = (timeoutSecs: any = 4): Promise<any> => invoke('discover_devices', { timeoutSecs });

/** 开始等待对方连入，立刻返回配对码。 */
export const pairListen = (port: any = 0, expiresDays: any = 0): Promise<any> => invoke('pair_listen', { port, expiresDays });

/** 主动连接对方完成配对。 */
export const pairWith = (addr: any, pin: any, expiresDays: any = 0): Promise<any> => invoke('pair_with', { addr, pin, expiresDays });

/** 查询配对进展。配对要等人操作，所以轮询这个。 */
export const pairStatus = (): Promise<any> => invoke('pair_status');

/** 取消配对，配对码立即作废。 */
export const pairCancel = (): Promise<any> => invoke('pair_cancel');

/* ---------------- 共享 ---------------- */

/** 开始共享一个目录。**不需要文件密码**：服务端只搬运密文。 */
export const startShare = (dir: any, port: any = 0, advertise: any = true): Promise<any> => invoke('start_share', { dir, port, advertise });

/** 停止共享。会注销 mDNS 广播。 */
export const stopShare = (): Promise<any> => invoke('stop_share');

/** 共享服务状态。 */
export const shareStatus = (): Promise<any> => invoke('share_status');

/* ---------------- 连接远端 ---------------- */

/** 连接一台已配对设备。addr 留空时自动在局域网里找。 */
export const remoteConnect = (fingerprint: any, addr: any = null): Promise<any> => invoke('remote_connect', { fingerprint, addr });

/** 断开远端连接。 */
export const remoteDisconnect = (): Promise<any> => invoke('remote_disconnect');

/** 拉取远端文件列表。每次都重新拉——对方可能改了共享内容。 */
export const remoteList = (): Promise<any> => invoke('remote_list');

/** 远端连接状态。 */
export const remoteStatus = (): Promise<any> => invoke('remote_status');

/** 输入新密码后重新解析远端列表。不重新拉，省一次往返。 */
export const remoteRelock = (): Promise<any> => invoke('remote_relock');

/** 远端文件里出现过的 vault 参数（已去重）。 */
export const remoteVaults = (): Promise<any> => invoke('remote_vaults');

/** 用系统默认程序打开一个未加密文件。
 *
 * 只接受后端登记过的 token，前端拿不到「打开任意路径」的能力——
 * 这也是没有引入 opener 插件的原因。
 */
export const openExternal = (
  token: any,
  chooseApplication = false,
  appearance = 'auto',
): Promise<any> => invoke('open_external', { token, chooseApplication, appearance });

/** Android 上由 omy 保存的扩展名 → 应用关联；桌面端返回 supported=false。 */
export const listFileAssociations = (): Promise<any> => invoke('list_file_associations');

/** 删除一条 Android 扩展名关联。 */
export const clearFileAssociation = (extension: string): Promise<any> =>
  invoke('clear_file_association', { extension });

/** 在系统文件管理器里定位一个本地文件或文件夹。加密条目也适用。 */
export const revealInFolder = (token: any): Promise<any> => invoke('reveal_in_folder', { token });

/* ---------------- 设置 ---------------- */

/** 读取整份配置。
 *
 * 一次取全部而不是逐项：设置页要显示十几项，逐项调用就是十几次 IPC。
 */
export const configGet = (): Promise<any> => invoke('config_get');

/** 写回整份配置。
 *
 * 同样整份写：分项写回会出现「改了两项、第一项成功第二项失败」的
 * 半截状态，而配置文件本身是原子写的，整份回写反而更安全。
 */
export const configSet = (config: any): Promise<any> => invoke('config_set', { config });

/** 查询配置文件与缓存/数据目录的位置。
 *
 * 便携模式下用户需要知道拷走哪个目录能带走全部状态。
 */
export const configPaths = (): Promise<any> => invoke('config_paths');

/** 上报一条用户操作到日志（仅传写死的动作标识，不传用户内容）。
 *  发了就算，失败也不影响操作——日志是辅助设施。 */
export const uiLog = (action: string, detail?: string | null): void => {
  try { invoke('ui_log', { action, detail: detail || null }); } catch { /* 忽略 */ }
};

/** 在系统文件管理器里打开日志目录（仅桌面端）。 */
export const openLogDir = (): Promise<any> => invoke('open_log_dir');

/**
 * 应用版本与 OMYFILE 格式版本，供设置页「关于」显示。
 * 版本来自后端编译期常量，避免在前端写死后发版漏改。
 */
export const appAbout = (): Promise<any> => invoke('app_about');

/* ---------------- 远程位置（WebDAV） ---------------- */

/** 添加一个 WebDAV 位置，返回其 id。
 *
 * 凭据只进后端，不留在前端——它们在 WebView 里没有任何用途，
 * 留着只是多一处泄露面。
 */
export const remotePlaceAdd = (p: any): Promise<any> => invoke('remote_place_add', {
    name: p.name,
    url: p.url,
    username: p.username || '',
    password: p.password || '',
    vendor: p.vendor || 'generic',
    writable: !!p.writable,
  });

/** 取一个 WebDAV 位置现在的设置，预填编辑框。不含密码。 */
export const remotePlaceForm = (id: string): Promise<WebdavForm> => invoke('remote_place_form', { id });

/** 修改一个 WebDAV 位置。`password` 传 null 表示沿用原来的。 */
export const remotePlaceEdit = (p: WebdavEdit): Promise<void> => invoke('remote_place_edit', { ...p });

/** 列出已注册的远程位置。返回项含 `caps` 能力位图。 */
export const remotePlaceList = (): Promise<any> => invoke('remote_place_list');

/** 移除一个远程位置。 */
export const remotePlaceRemove = (id: any): Promise<any> => invoke('remote_place_remove', { id });

/** 浏览远程目录，返回已识别加密状态的条目。
 *
 * 条目上的 `probe_failed` 与 `unlocked === false` 是**两回事**：
 * 前者是没读到（网络），后者是密码不对。界面必须分开显示，
 * 否则用户会对着网络故障反复试密码。
 */
export const remoteBrowse = (placeId: any, dir: any): Promise<any> => invoke('remote_browse', { placeId, dir });

/** 查询某个远程目录下的**有效**能力（按目录，不是位置级的那个上界）。
 *
 * 位置级能力（`remotePlaceList` 返回项里的 `caps`）对「对话即目录」的位置只是
 * 上界：同一位置里有的目录可写、有的只读。照上界渲染会点亮必然失败的菜单项，
 * 所以进目录后要用这个命令收窄。失败时**按只读处理**，不要回落到上界。
 */
export const remoteEffectiveCaps = (placeId: any, dir: any): Promise<any> => invoke('remote_effective_caps', { placeId, dir });

/** 重新探测远程目录里的单个文件（「未能读取」条目就地重试，不重载整屏）。 */
export const remoteProbeEntry = (placeId: any, id: any, size: any, name: any): Promise<any> => invoke('remote_probe_entry', { placeId, id, size, name: name ?? null });

/**
 * 订阅「边扫边出」：remote_browse 先返回一屏骨架，后台每识别完一个文件
 * 就推一条 payload `{ place_id, dir, entry }`，前端就地替换同 id 骨架。
 * 返回 unlisten。
 */
export const onRemoteEntry = (handler: (payload: any) => void): Promise<() => void> =>
  listen('remote-entry', (e) => handler(e.payload));


/** 把已解锁的远程 `.omy` 流式解密到本地目录（只读位置也保留的主要用途）。
 *  嵌套文件引用走 snake_case（与 EncryptRequest 等一致），顶层参数走 camelCase。 */
export const remoteDecryptToLocal = (placeId: any, path: any, size: any, serverName: any, destDir: any): Promise<any> => invoke('remote_decrypt_to_local', {
    req: { place_id: placeId, path, size, server_name: serverName },
    destDir,
  });

/** 打开一个远程 `.omy`，换回播放令牌。
 *
 * 后端在此时读完整头部、用当前会话密钥试解，并构造带密文块缓存的来源。
 * 返回 `unlocked:false` 表示是 omy 但密码不对（区别于网络错误），
 * `not_encrypted:true` 表示根本不是 omy。
 */
/** 在服务端搜索。
 *
 * **这会把搜索词发送到服务端。** 与 remoteBrowse 分成两个函数而不是加一个
 * 参数，是为了让这件事在调用点上就看得见——合成一个再用 flag 区分的话，
 * 界面很容易在某条路径上忘了给提示，而用户不会知道自己搜的词出去了。
 *
 * 返回的是**候选集**：服务端搜的是消息文字与说明，omy 加密文件的真实文件名
 * 它永远没有。精筛要在本地按解出来的名字再做一轮。
 */
export const remoteSearch = (placeId: any, dir: any, query: any): Promise<any> => invoke('remote_search', { placeId, dir, query });

export const remotePlaceOpen = (
  placeId: string,
  path: string,
  size: number,
  name?: string | null,
  serverName?: string | null,
): Promise<any> => invoke('remote_place_open', {
    target: { placeId, path, size, name: name ?? null, serverName: serverName ?? null },
  });

/** 关闭一个远程播放来源（播放结束时调用）。 */
export const remotePlaceClose = (token: any): Promise<any> => invoke('remote_place_close', { token });

/** 把 WebDAV 文件交给 Android 外部应用；editable=false 时只授读取权限。 */
export const externalEditOpen = (req: {
  placeId: string;
  path: string;
  name: string;
  mime: string;
  editable: boolean;
}): Promise<any> => invoke('external_edit_open', { req });

/** 检查外部编辑会话并立即同步有变化的文件。 */
export const externalEditSyncNow = (): Promise<ExternalSyncSummary> => invoke('external_edit_sync_now');

/** 远端已被别处修改、本地也改过的文件。 */
export const externalEditConflicts = (): Promise<ExternalConflict[]> => invoke('external_edit_conflicts');

/** 决定一个冲突保留哪一份，随后立即同步。 */
export const externalEditResolve = (id: string, keep: ExternalKeep): Promise<ExternalSyncSummary> =>
  invoke('external_edit_resolve', { id, keep });

/** 查询远程密文缓存用量 {used, limit, root}。 */
export const remoteCacheUsage = (): Promise<any> => invoke('remote_cache_usage');

/** 立即清空远程密文缓存，返回清空后占用。 */
export const remoteCacheClear = (): Promise<any> => invoke('remote_cache_clear');

/** 缓存设置变更后让后端按新上限/目录重建缓存。 */
export const remoteCacheApply = (limit: any, cacheDir: any): Promise<any> => invoke('remote_cache_apply', { limit, cacheDir });

/** 在系统文件管理器中打开缓存目录（桌面端）。 */
export const remoteCacheOpenDir = (): Promise<any> => invoke('remote_cache_open_dir');

/** 查单个远程文件的密文块缓存覆盖情况：
 *  {cached_blocks,total_blocks,cached_bytes,fully_cached}，不下载载荷。 */
export const remoteCacheFileStat = (placeId: any, path: any, size: any, serverName: any = null): Promise<any> => invoke('remote_cache_file_stat', {
    req: { place_id: placeId, path, size, server_name: serverName },
  });

/** 列一个对话里的消息（以文件为主线的消息视图）。
 *
 * 只读：不发消息、不做回复关系 / 转发 / reactions / 已读状态。
 * 用途是让用户按时间线找文件——「我记得上周发过一个东西」。
 *
 * 广播频道没有这个视图（ToS 3.3 的 sponsored messages 要求），
 * 后端会回 `tg_broadcast_no_messages`。
 */
export const remoteMessages = (placeId: any, dir: any, before: any = null): Promise<any> => invoke('remote_messages', { placeId, dir, before });

/** 以某条消息为中心拉取一段（引用跳转 / 定位源消息）。
 *  返回 { rows, oldest, newest, found }：rows 升序、两端游标供双向续翻、
 *  found 表示目标是否真的拉到了（拉不到别假装定位成功）。 */
export const remoteMessagesAround = (placeId: any, dir: any, around: any): Promise<any> => invoke('remote_messages_around', { placeId, dir, around });

/** 拉取某条消息**之后（更新方向）**的一页（新→旧）。
 *  引用跳到历史中间后往顶部滚，用它把更新的消息补到列表头部。 */
export const remoteMessagesAfter = (placeId: any, dir: any, after: any): Promise<any> => invoke('remote_messages_after', { placeId, dir, after });

/** 列出一个远程目录容器里的条目。
 *
 * 参数是 `remotePlaceOpen` 颁发的播放句柄 token，不是位置 id + 路径：
 * 容器明文不在磁盘上、要按需解，而那个句柄背后挂着已建好的远程源与缓存。
 *
 * 只读头部，不下载载荷——几百 MB 的容器也能先「进去看看」。
 */
export const remoteListContainer = (token: any): Promise<any> => invoke('remote_list_container', { token });

/** 把一个远程文件转为永久缓存。
 *
 * **这是一次真实的下载任务**：按服务端文件名保存完整远端原文件，耗时与文件
 * 大小成正比。只有完整同步并原子提交后才算成功，半成品不会被当作可离线文件。
 */
export const remoteCachePin = (placeId: any, path: any, size: any, displayName: any, serverName: any): Promise<any> => invoke('remote_cache_pin', {
    req: { place_id: placeId, path, size, name: displayName, server_name: serverName },
  });

/** 取消永久缓存，删除完整原文件；已有临时分块仍由 LRU 管理。 */
export const remoteCacheUnpin = (placeId: any, path: any, size: any, serverName: any): Promise<any> => invoke('remote_cache_unpin', {
    req: { place_id: placeId, path, size, server_name: serverName },
  });

/** 启动一条远程位置间复制任务；命令立即返回任务 id，字节搬运在后台进行。 */
export const remoteCopy = (req: {
  source: { place_id: string; path: string; size: number; name: string | null };
  target_place_id: string;
  target_dir: string;
  target_name: string;
  mode: 'permanent_cache' | 'memory';
}): Promise<number> => invoke('remote_copy', { req });

/** 上传一批本地文件到远程目录。
 *
 * 逐个返回成败：部分成功是常态，压成一个布尔的话用户不知道哪些传上去了，
 * 再传一次就产生重复文件。
 */
export const remoteUpload = (placeId: string, dir: string, paths: string[]): Promise<UploadOutcome[]> =>
  invoke('remote_upload', { placeId, dir, paths });

/** 删除单个远程文件的本地密文块，返回 {freed_bytes}；只读位置也允许。 */
export const remoteCacheRemoveFile = (placeId: any, path: any, size: any): Promise<any> => invoke('remote_cache_remove_file', {
    req: { place_id: placeId, path, size },
  });

/* ---------------- Telegram 扫码登录 ---------------- */

/** 这台机器能不能安全保存 Telegram 登录态。
 *
 * 要在**开始扫码之前**问：答案为否时先告诉用户「这台机器上登录态存不住，
 * 每次启动都要重新扫一次」，而不是等他扫完了才说。
 */
export const telegramCanPersist = (): Promise<any> => invoke('telegram_can_persist');

/** 列出完整原文件永久缓存。每项含 kind/source/item_id/name/relative_dir/used_bytes。 */
export const remoteCacheListPinned = (): Promise<any> => invoke('remote_cache_list_pinned');

/** 按后端返回的安全相对目录删除一个完整永久文件；纯本地、不碰网络。 */
export const remoteCacheUnpinByKey = (relativeDir: any): Promise<any> => invoke('remote_cache_unpin_by_key', { relativeDir });

/** 扫码登录时 session 的暂存账号名，必须与后端 `PENDING_ACCOUNT` 一致。
 *
 * 扫码**先于位置存在**：用户点「添加」时还没有位置 id，而 session 必须在
 * 登录成功那一刻立刻落盘（中途任何失败都会让这次已在服务端生效的登录白费，
 * 重新登录要再扫一次码、还可能撞 FLOOD_WAIT）。后端先落到这个固定名字下，
 * 等位置建好再改名过去。
 *
 * 它不会和真实位置撞名：位置 id 由注册表统一发放、形如 `p<N>`。 */
export const TG_PENDING_ACCOUNT = 'pending';

/** 扫描 Telegram 群组并按筛选条件建立“总任务 + 下载子任务”。 */
export const telegramCacheAll = (req: any): Promise<any> => invoke('telegram_cache_all', { req });

/** 高级搜索：按条件扫描一个对话的历史，返回一页命中（新→旧）。cursor 传上一页
 *  返回的 cursor，首页传 null；每页可能无命中但游标仍会前进。 */
export const telegramAdvancedSearch = (req: {
  place_id: string;
  dir: string;
  query: TgAdvancedQuery;
  cursor: string | null;
  limit: number;
}): Promise<TgSearchPage> => invoke('telegram_advanced_search', { req });

/** 对高级搜索的命中执行批量动作，建立一个全局传输/后台任务并立即返回。
 *  selection 为 all 时后端按同一个 query 重新遍历全部历史，不依赖前端已加载多少。 */
export const telegramAdvancedBatch = (req: {
  place_id: string;
  dir: string;
  query: TgAdvancedQuery;
  selection: TgSelection;
  action: TgBatchAction;
  target?: TgBatchTarget;
}): Promise<{ task_id: string }> => invoke('telegram_advanced_batch', { req });
/** 当前全部传输任务（下载 / 上传 / 永久保留三类汇总）。 */
export const transferList = (): Promise<any> => invoke('transfer_list');

/** 取消一条任务。执行体会在下一个分片边界干净退出。 */
export const transferCancel = (id: any): Promise<any> => invoke('transfer_cancel', { id });

/** 重试一条失败任务。只对后端标记为可重试的失败有意义；
 * 是否复用进度由具体任务模式与目标协议决定。 */
export const transferRetry = (id: any): Promise<any> => invoke('transfer_retry', { id });

/** 暂停或继续单条任务；总任务会级联全部子任务。 */
export const transferPause = (id: any, paused: boolean): Promise<any> => invoke('transfer_pause', { id, paused });

/** 全部暂停 / 全部继续。 */
export const transferPauseAll = (paused: any): Promise<any> => invoke('transfer_pause_all', { paused });

/** 清除已结束的任务（完成 / 失败 / 取消）。 */
export const transferClearDone = (): Promise<any> => invoke('transfer_clear_done');

/** 当前用的是内置 api_id 还是用户自己的。不返回 api_hash（它是凭据）。 */
export const telegramApiIdStatus = (): Promise<any> => invoke('telegram_api_id_status');

/** 保存用户自己的 api_id / api_hash。格式不合法时报 tg_bad_api_id。 */
export const telegramApiIdSave = (apiId: any, apiHash: any): Promise<any> => invoke('telegram_api_id_save', { apiId, apiHash });

/** 恢复使用内置的那一份。 */
export const telegramApiIdReset = (): Promise<any> => invoke('telegram_api_id_reset');

/** 用全局 Telegram 代理策略做登录前连通性检查。 */
export const telegramCheckConnection = (): Promise<any> => invoke('telegram_check_connection');

/** 列出当前 Telegram 账号中实际可写、可接收转发的群组或个人。 */
export const telegramForwardTargets = (placeId: string): Promise<any> =>
  invoke('telegram_forward_targets', { placeId });

/** Telegram 原生批量转发；不下载媒体、不重新上传。 */
export const telegramForwardMessages = (
  placeId: string,
  sourceDir: string,
  targetDir: string,
  messageIds: number[],
): Promise<number> => invoke('telegram_forward_messages', {
  placeId, sourceDir, targetDir, messageIds,
});

/** 新建一个初始成员只有当前账号的超级群。 */
export const telegramCreateSelfGroup = (placeId: string, title: string): Promise<any> =>
  invoke('telegram_create_self_group', { placeId, title });

/** 批量查一批远程文件的缓存状态（本地查询，不碰网络）。 */
export const remoteCacheFileStats = (reqs: any): Promise<any> => invoke('remote_cache_file_stats', { reqs });

/** 从某条消息之前再取一页文件（对话即目录的位置才有）。 */
export const remoteBrowseMore = (placeId: any, dir: any, before: any): Promise<any> => invoke('remote_browse_more', { placeId, dir, before });

/** 按媒体分栏列对话：tab=media/file/link/audio/gif，before=0 为首屏，
 *  limit 前端按视口估。 */
export const remoteBrowseTab = (placeId: any, dir: any, tab: any, before: any, limit: any): Promise<any> => invoke('remote_browse_tab', { placeId, dir, tab, before: before || 0, limit: limit || 0 });

/** 元数据 blob 落盘缓存（对话列表/文件列表快照）：字节数组进磁盘 LRU。 */
export const remoteMetaPut = (kind: any, key: any, bytes: any): Promise<any> => invoke('remote_meta_put', { kind, key, data: Array.from(bytes) });

/** 读回元数据 blob；未命中返回 null。返回字节数组。 */
export const remoteMetaGet = (kind: any, key: any): Promise<any> => invoke('remote_meta_get', { kind, key });

/** 一页多少条。界面据它判断还有没有更多。 */
export const remotePageSize = (): Promise<any> => invoke('remote_page_size');

/** 当前对话是否开了「受保护内容」。
 *
 * 只影响是否显示一行告知。非 Telegram 位置恒为 false。 */
export const remoteDirProtected = (placeId: any, dir: any): Promise<any> => invoke('remote_dir_protected', { placeId, dir });

/** 返回全局 Telegram 代理策略当前解析到的实际地址，仅供只读展示。 */
export const telegramSuggestProxy = (): Promise<any> => invoke('telegram_suggest_proxy');

/** 只读取此刻的系统代理，供全局设置页展示自动模式的当前值。 */
export const telegramSystemProxy = (): Promise<any> => invoke('telegram_system_proxy');

/** 这份登录态可用吗（判的是 auth key 在不在，不是文件在不在）。
 *
 * 多账号之后 session 按账号分别存放，所以必须指明问的是哪一份——
 * 不分账号地问「有没有登录过」，会让加第二个账号时显示成已登录。 */
export const telegramHasSession = (placeId: any): Promise<any> => invoke('telegram_has_session', { placeId });

/** 只把位置从列表里摘掉，**保留本机登录态**：之后可以直接加回来、不必重扫。
 *
 * 与 `telegramPlaceDeleteAccount` 的区别是后者不可撤销，所以分成两个命令、
 * 界面上也分成两个入口——做成一个带开关的入口，少点一下就会走到
 * 破坏性更强的那一侧。 */
export const telegramPlaceDetach = (placeId: any): Promise<any> => invoke('telegram_place_detach', { placeId });

/** 从列表移除过、登录态还在本机的 Telegram 账号。 */
export const telegramDetachedList = (): Promise<DetachedAccount[]> => invoke('telegram_detached_list');

/** 把移除过的账号加回列表，不用重新登录。 */
export const telegramPlaceReattach = (placeId: string): Promise<void> => invoke('telegram_place_reattach', { placeId });

/** 删除账号：摘掉位置**并**删掉本机登录态，下次要重新扫码或导入 tdata。 */
export const telegramPlaceDeleteAccount = (placeId: any): Promise<any> => invoke('telegram_place_delete_account', { placeId });

/** 改这个位置在本机的显示名。只改本地，不动服务端的账号资料。
 *
 * 默认名取服务端昵称，但两个账号完全可能同名（同一个人的大小号），
 * 那时侧栏上就分不清谁是谁，所以必须允许改。 */
export const telegramPlaceRename = (placeId: any, name: any): Promise<any> => invoke('telegram_place_rename', { placeId, name });

/** 这个 Telegram 位置的登录态是否已加密（per-place 密码槽）。侧栏据此显示锁标识。 */
export const telegramPlaceEncrypted = (placeId: any): Promise<any> => invoke('telegram_place_encrypted', { placeId });

/** 显式加密此位置：用**现场输入的密码**保护登录态（与普通文件加密同款）。
 *  kdfProfile: interactive/moderate/sensitive。返回是否真的改变了状态。 */
export const telegramPlaceEncrypt = (placeId: any, password: any, kdfProfile: any = 'moderate'): Promise<any> => invoke('telegram_place_encrypt', { placeId, password, kdfProfile });

/** 取消加密此位置：转回默认（机器密钥）保护。需当前有能打开它的密码。 */
export const telegramPlaceDecrypt = (placeId: any): Promise<any> => invoke('telegram_place_decrypt', { placeId });

/** 用现场输入的密码解锁一个锁定的加密位置。返回是否解出。 */
export const telegramPlaceUnlock = (placeId: any, password: any): Promise<any> => invoke('telegram_place_unlock', { placeId, password });

/** 用现场输入的密码取消加密一个位置（当前会话没有它 KEK 时走这条）。返回是否改动。 */
export const telegramPlaceDecryptPw = (placeId: any, password: any): Promise<any> => invoke('telegram_place_decrypt_pw', { placeId, password });

/** 退出账号：连本机保存的登录态一起删掉，下次要重新扫码或导入 tdata。
 *
 * 用的是 `delete_account` 而非 `detach`：用户点「退出」期望登录态真的没了，
 * 而 detach 只摘位置、session 还在，下次打开会发现自己还登着。
 *
 * 登录对话框传 `TG_PENDING_ACCOUNT`（此时位置尚未创建），
 * 命令里的 `reg.remove` 那一步对它是空操作。 */
export const telegramForgetSession = (placeId: any): Promise<any> => invoke('telegram_place_delete_account', { placeId });

/** 探测 tdata 导入的前提：客户端在不在跑、有没有自动找到 tdata。
 *
 * 返回 `{ client_running, candidates }`。**`candidates` 为空是常态**：
 * 便携版跟着 exe 走、可以在任意盘，自动发现必然落空。此时要**就地**
 * 给路径输入框，而不是显示「未检测到」——那等于把「需要你补个信息」
 * 显示成「不支持」，用户看到就走了。
 */
export const telegramTdataProbe = (): Promise<any> => invoke('telegram_tdata_probe');

/** 这个路径像 tdata 吗。用于即时反馈：选错目录当场说，
 *  而不是等用户填完密码、点了导入、跑完一轮解密才报错。 */
export const telegramTdataCheck = (path: any): Promise<any> => invoke('telegram_tdata_check', { path });

/** 从 tdata 导入登录态并连接，返回位置 id。
 *
 * `passcode` 是 **Telegram Desktop 的本地密码**，不是两步验证的云密码。
 * 有没有设置事先无法预知，所以第一次调用不传；若报
 * `tg_tdata_need_passcode` 再向用户要，然后带着它重调。
 */
export const telegramTdataImport = (path: any, passcode: any): Promise<any> => invoke('telegram_tdata_import', { path, passcode });

export const feishuAppCheck = (request: FeishuLoginRequest): Promise<{handle:string;report:FeishuAppPreflight}> => invoke('feishu_app_check', { request });
export const feishuLoginStart = (request: FeishuLoginRequest): Promise<FeishuLoginStarted> => invoke('feishu_login_start', { request });
export const feishuLoginFinish = (handle: string): Promise<string> => invoke('feishu_login_finish', { handle });
export const feishuLoginCancel = (handle: string): Promise<void> => invoke('feishu_login_cancel', { handle });
export const onFeishuPermission = (handler: (payload: { issue: FeishuPermissionIssue; placeId?: string }) => void): Promise<() => void> => listen('feishu://permission', e => handler(e.payload as { issue: FeishuPermissionIssue; placeId?: string }));
export const feishuPermissionCheck = (placeId: string): Promise<FeishuPermissionReport> => invoke('feishu_permission_check', { placeId });
/** 有 `checkHandle` 时后端直接打开检查结果算好的链接（含是否需要管理权限），前端不再自拼 scope。 */
export const feishuPermissionOpen = (appId: string, scopes: string[], writable?: boolean, checkHandle?: string): Promise<void> => invoke('feishu_permission_open', { appId, scopes, writable, checkHandle: checkHandle ?? null });
export const feishuAuthorizationOpen = (handle: string): Promise<void> => invoke('feishu_authorization_open', { handle });

/** 开始扫码登录。代理由后端统一按全局设置解析。 */
export const telegramLoginStart = (): Promise<any> => invoke('telegram_login_start');

/** 提交两步验证的云密码。 */
export const telegramSubmitPassword = (password: any): Promise<any> => invoke('telegram_submit_password', { password });

/** 取消登录（关掉登录界面时必须调，否则那条连接会一直占着配额）。 */
export const telegramLoginCancel = (): Promise<any> => invoke('telegram_login_cancel');

/** 用已保存的登录态连上 Telegram，并注册成一个远程位置，返回位置 id。
 *
 * 幂等：已经连过就返回原来那个 id，不会在侧栏里堆出两个 Telegram。
 */
export const telegramPlaceConnect = (): Promise<any> => invoke('telegram_place_connect');

/**
 * 订阅扫码登录进度。payload 形如 `{ phase, ... }`：
 * `connecting` / `qr` / `migrating` / `need_password` / `done` / `failed`。
 * 返回 unlisten。
 */
export const onTelegramLogin = (handler: (payload: any) => void): Promise<() => void> =>
  listen('telegram-login', (e) => handler(e.payload));

// ---- 手机号登录（与扫码并列的一条路）----

/** 开始手机号登录。立刻返回，进度走 `onTelegramPhoneLogin` 推送。 */
export const telegramPhoneStart = (): Promise<any> => invoke('telegram_phone_start');

/** 提交手机号（含国家码，如 +8613800138000）。 */
export const telegramPhoneSubmitPhone = (phone: any): Promise<any> => invoke('telegram_phone_submit_phone', { phone });

/** 提交验证码。 */
export const telegramPhoneSubmitCode = (code: any): Promise<any> => invoke('telegram_phone_submit_code', { code });

/** 提交手机号登录的 2FA 云密码。 */
export const telegramPhoneSubmitPassword = (password: any): Promise<any> => invoke('telegram_phone_submit_password', { password });

/** 请求重新发码。 */
export const telegramPhoneResend = (): Promise<any> => invoke('telegram_phone_resend');

/** 取消手机号登录。 */
export const telegramPhoneCancel = (): Promise<any> => invoke('telegram_phone_cancel');

/**
 * 订阅手机号登录进度。payload 形如 `{ phase, ... }`：
 * `connecting` / `awaiting_phone` / `code_sent` / `need_password` /
 * `done` / `failed`。返回 unlisten。
 */
export const onTelegramPhoneLogin = (handler: (payload: any) => void): Promise<() => void> =>
  listen('telegram-phone-login', (e) => handler(e.payload));


// ---- 虚拟远程位置（本地收藏夹式，只存对真实远程文件的引用）----

/** 列出所有虚拟远程位置，返回 [{ id, name }]（供侧栏）。 */
export const virtualPlaces = (): Promise<any> => invoke('virtual_places');

/** 新建一个虚拟远程位置，返回它的 id。 */
export const virtualCreate = (name: any): Promise<any> => invoke('virtual_create', { name });

/** 在某个虚拟位置的某文件夹下新建子文件夹（parentFolder 为空=根），返回新文件夹 id。 */
export const virtualAddFolder = (placeId: any, parentFolder: any, name: any): Promise<any> => invoke('virtual_add_folder', { placeId, parentFolder, name });

/** 往某个虚拟位置的某文件夹里加一条引用（req 见 AddRefReq，camelCase）。返回 ref_id。
 *  req: { placeId, folder, source, dirId, fileId, snapshotName, snapshotSize } */
export const virtualAddRef = (req: any): Promise<any> => invoke('virtual_add_ref', { req });

/** 浏览一个虚拟位置的某文件夹（folder 为空=根）。返回 VirtualEntry[]（含源三态）。 */
export const virtualBrowse = (placeId: any, folder: any): Promise<any> => invoke('virtual_browse', { placeId, folder });

/** 列出一个虚拟位置的全部文件夹（扁平化+depth），供树形目标选择器。返回 FolderNode[]。 */
export const virtualFolders = (placeId: any): Promise<any> => invoke('virtual_folders', { placeId });

/** 删除一个虚拟位置。返回是否删了。 */
export const virtualDelete = (placeId: any): Promise<any> => invoke('virtual_delete', { placeId });

/** 重命名一个虚拟位置。 */
export const virtualRename = (placeId: any, name: any): Promise<any> => invoke('virtual_rename', { placeId, name });

/** 重命名虚拟位置内的文件夹（folder 为文件夹 id，不能是根空串）。 */
export const virtualRenameFolder = (placeId: any, folder: any, name: any): Promise<any> =>
  invoke('virtual_rename_folder', { placeId, folder, name });

/** 删除虚拟位置内的文件夹（连同子树引用），返回移除的引用条数。 */
export const virtualRemoveFolder = (placeId: any, folder: any): Promise<any> =>
  invoke('virtual_remove_folder', { placeId, folder });

/** 删除一条引用。 */
export const virtualRemoveRef = (placeId: any, refId: any): Promise<any> =>
  invoke('virtual_remove_ref', { placeId, refId });

/** 在同一虚拟位置内移动（剪切）一条引用到另一文件夹。 */
export const virtualMoveRef = (placeId: any, refId: any, destFolder: any): Promise<any> =>
  invoke('virtual_move_ref', { placeId, refId, destFolder });

/** 把若干引用复制到（可跨位置的）目标文件夹。 */
export const virtualCopyRefs = (req: any): Promise<any> => invoke('virtual_copy_refs', { req });

/** 用密码加密一个虚拟位置。vaults 是同密码的本地/远程 vault 材料
 *  （{salt,mKib,t,p}），解锁虚拟位置时据此重派生 KEK 自动解锁那些文件。 */
export const virtualEncrypt = (req: { placeId: string; password: string; vaults: any[] }): Promise<any> =>
  invoke('virtual_encrypt', { req });

/** 用密码解锁一个加密虚拟位置。 */
export const virtualUnlock = (placeId: any, password: any): Promise<any> =>
  invoke('virtual_unlock', { placeId, password });

/** 锁定一个虚拟位置（清空本会话明文）。 */
export const virtualLock = (placeId: any): Promise<any> => invoke('virtual_lock', { placeId });

/** 查询单个虚拟位置的加密/解锁态。 */
export const virtualLockState = (placeId: any): Promise<any> => invoke('virtual_lock_state', { placeId });
