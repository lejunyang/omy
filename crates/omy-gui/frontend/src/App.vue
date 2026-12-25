<script setup lang="ts">
/** 根组件。
 *
 * 负责编排四件事：文件管理器主体、加密对话框、解锁对话框、预览层。
 *
 * # 双击一个条目会发生什么
 *
 * - 目录 → 进去
 * - 未加密文件，能在应用内看的（图片/视频/音频/文本）→ 应用内预览
 * - 未加密文件，看不了的（PDF、压缩包、Office…）→ 交给系统默认程序
 * - 加密文件且已解锁 → 应用内预览
 * - 加密文件但锁着 → 弹密码框
 *
 * 未加密文件走的是 `omystream://localhost/plain/<token>`，与加密文件
 * **共用同一个预览组件**。这不是为了省代码，是为了让两者的播放行为
 * 不可能产生差异——分成两套的话，迟早出现「加密的能拖进度条、
 * 没加密的反而不能」这种荒唐事。
 *
 * 读未加密文件不产生任何新的明文：它本来就以明文躺在磁盘上。
 * 这与文档 §3 的 L2（临时解密文件）是两回事，那条针对的是把
 * 加密内容解出来写到磁盘。
 *
 * 这条分支写在这里而不是散在组件里，因为它是**交互策略**，
 * 改动频繁且需要一眼看全。
 */

import { ref, computed, onMounted, onBeforeUnmount } from 'vue';
import * as api from './api';
import * as i18n from './i18n';
import {
  state,
  navigate,
  canGoUp,
  goUp,
  reload,
  setNotice,
  loadPlaces,
  ensureRemoteListeners,
  restoreStartupDir,
  loadStorageAccess,
  encryptSelected,
  restoreSelected,
  tryDeviceUnlock,
  tryPasswordManagerUnlock,
  tryUnlock,
  lock,
  applyLockedState,
  switchLanguage,
  applyLanguage,
  afterPlaceAdded,
  createVirtualPlaceOnly,
  openPlaceBrowserAt,
  encryptTelegramPlace,
  confirmTgEncrypt,
  cancelVirtualEncrypt,
  confirmVirtualEncrypt,
  cancelVirtualUnlock,
  confirmVirtualUnlock,
  cancelTgEncrypt,
  confirmTgUnlock,
  cancelTgUnlock,
  reloadRemotePlaces,
  reloadRemoteDir,
  openPlaceBrowser,
  closePlaceBrowser,
  leaveOverlays,
  selectAll,
  moveSelection,
  visibleEntries,
  enrich,
  encryptable,
  restorable,
  refreshDeviceOverview,
  connectRemote,
  tryUnlockRemote,
  openWithSystem,
  enterContainer,
  enterContainerDir,
  canRename,
  clearRetry,
  manageKey,
  generateRecovery,
  restoreWithRecovery,
  retryKeyFiles,
  ctxMenu,
  recoveryGeneratable,
  recoveryUsable,
  ctxItems,
  openContextMenu,
  closeContextMenu,
  doDelete,
  doRename,
  doCreateFolder,
  // 右键菜单的「密码管理」与「在文件管理器中显示」要用这两个。
  // 漏掉它们不会有构建错误，只在点菜单那一刻抛 ReferenceError，
  // 而 onCtxPick 的异常没人接——表现就是「点了完全没反应」。
  keyManageable,
  revealEntry,
  trashSupported,
  openUploadToLocal,
  closeTransfers,
  remoteGoUp,
  disconnectRemote,
} from './store';
import MainScreen from './components/MainScreen.vue';
import EncryptDialog from './components/EncryptDialog.vue';
import RestoreDialog from './components/RestoreDialog.vue';
import UnlockDialog from './components/UnlockDialog.vue';
import ContextMenu from './components/ContextMenu.vue';
import KeyDialog from './components/KeyDialog.vue';
import RecoveryDialog from './components/RecoveryDialog.vue';
import NameDialog from './components/NameDialog.vue';
import PreviewOverlay from './components/PreviewOverlay.vue';
import DevicePanel from './components/DevicePanel.vue';
import RemoteScreen from './components/RemoteScreen.vue';
import PlaceBrowser from './components/PlaceBrowser.vue';
import TransferScreen from './components/TransferScreen.vue';
import SettingsDialog from './components/SettingsDialog.vue';
import NewRemoteDialog from './components/NewRemoteDialog.vue';
import FeishuLoginDialog from './components/FeishuLoginDialog.vue';
import FeishuPermissionDialog from './components/FeishuPermissionDialog.vue';
import { permissionDialog } from './feishu-permissions';
import RemotePlaceDialog from './components/RemotePlaceDialog.vue';
import TgEncryptDialog from './components/TgEncryptDialog.vue';
import TgUnlockDialog from './components/TgUnlockDialog.vue';
import VirtualPickerDialog from './components/VirtualPickerDialog.vue';
import UploadTargetDialog from './components/UploadTargetDialog.vue';
import TelegramForwardDialog from './components/TelegramForwardDialog.vue';
import TelegramCacheAllDialog from './components/TelegramCacheAllDialog.vue';
import TelegramAdvancedSearchDialog from './components/TelegramAdvancedSearchDialog.vue';
import TelegramLoginDialog from './components/TelegramLoginDialog.vue';
import PasswordManagerDialog from './components/PasswordManagerDialog.vue';
import type { ExternalConflict, PasswordManagerCredential, PasswordManagerStatus } from './types';
import AskDialog from './components/AskDialog.vue';
import ExternalConflictDialog from './components/ExternalConflictDialog.vue';
import { askConfirm, askText } from './ask';
import { initAutoLock, configureAutoLock } from './autolock';
import { registerMobileBack, dispatchBack, type BackSource } from './mobile-platform';
import { isMobile } from './viewport';

/** 设置对话框是否打开。 */
const showSettings = ref(false);
/** 远程位置类型选择弹窗是否打开。 */
const showNewRemote = ref(false);
/** WebDAV 添加表单是否打开。 */
const showAddPlace = ref(false);
/** Telegram 登录对话框是否打开。 */
const showTelegramLogin = ref(false);
const showFeishuLogin = ref(false);
const reauthorizeFeishu = ref<string | undefined>();
function onFeishuReauthorize(placeId: string) { permissionDialog.value = null; reauthorizeFeishu.value = placeId; showFeishuLogin.value = true; }
async function onFeishuDone(id: string) {
  showFeishuLogin.value = false;
  await afterPlaceAdded(id);
  state.placeBrowserOpen = true;
}

/** 扫码登录结束。
 *
 * 登录态是否落盘要如实转达：存不住时用户下次打开又要扫码，不说清楚
 * 他会以为程序把他登出了。
 */
async function onTelegramDone({ sessionSaved, placeId, duplicate }) {
  showTelegramLogin.value = false;
  setNotice(sessionSaved ? i18n.t('tg.session_saved') : i18n.t('tg.session_not_saved'));
  // 登录完就把它接成一个远程位置并进去。
  //
  // 不停在「登录成功」那句提示上：用户扫码是为了看里面的文件，
  // 停在提示上等于让他自己去找入口，而那个入口刚刚才出现。
  try {
    state.placeBrowserOpen = true;
    // 两条登录路径在这里分流，依据是「后端有没有给我位置 id」这个事实，
    // 不是猜现在走的是哪条路：
    //   tdata 导入 —— 命令内部已经建好位置，直接用它返回的 { id, duplicate }；
    //   扫码     —— session 落在 PENDING_ACCOUNT 下，位置要等 connect 才建。
    // 混用的后果很实际：对 tdata 再调一次 connect，它读不到 PENDING 里的
    // session 就报「尚未登录」（而位置已经建好了），或者拿上次扫码残留的
    // session 又建一个**别的账号**的位置
    let id = placeId;
    let dup = duplicate === true;
    if (!id) {
      // 扫码 / 手机号：这里才真正建位置，后端返回 { id, duplicate }
      const r = await api.telegramPlaceConnect();
      id = r.id;
      dup = r.duplicate === true;
    }
    // 命中已有账号：不新建、跳到已有位置，并明确告诉用户「已经加过了」——
    // 不静默（用户会以为没生效又点一次），也不报错（他没做错事）
    if (dup) setNotice(i18n.t('tg.account_already_added'));
    else {
      // 添加成功后的**可选**加密：默认不加密，问一次让用户选，可跳过。
      // 取消 = 保持默认（不加密）；只有确认才转成 per-place 槽。
      // 用 confirm 而非强制步骤：加密是可选的，不该挡在进入位置的路上。
      if (await askConfirm({ title: i18n.t('rplace.encrypt_offer') })) {
        await encryptTelegramPlace(id);
      }
    }
    await afterPlaceAdded(id);
  } catch (e) {
    // 按错误码给话，不要把 Error 对象丢进 te()——那会落到通用「内部错误」，
    // 把「没登录态 / 登录态失效 / 网络不通」三种抹平成一句，
    // 而它们要引导用户做的事完全不同
    setNotice(i18n.te(api.errCode(e), i18n.t('tg.connect_failed')));
  }
}

/** 远程位置添加成功：刷新列表并直接进去。
 *
 * 不留在原地——用户刚填完一串地址和密码，想看到的是里面有什么，
 * 而不是回到一个看不出有没有添加成功的界面。
 */
async function onPlaceAdded(id) {
  showAddPlace.value = false;
  // 从桌面侧栏直接添加时浏览器可能还没开，这里保证添加后落在云盘视图里
  state.placeBrowserOpen = true;
  await afterPlaceAdded(id);
}

/** 改完 WebDAV 位置。正在浏览它时重新载入，用的是新地址和新密码。 */
async function onPlaceEdited() {
  const id = state.editPlaceFor;
  state.editPlaceFor = null;
  await reloadRemotePlaces();
  setNotice(i18n.t('rplace.edited'));
  if (id && state.remotePlace === id) await openPlaceBrowserAt(id);
}

/** 移除过的 Telegram 账号加回来了，直接进去。 */
async function onTelegramReattached(id: string) {
  showNewRemote.value = false;
  state.placeBrowserOpen = true;
  await afterPlaceAdded(id);
}

/** 统一新建入口选中一种位置类型后，进入对应的既有流程。 */
async function onNewRemotePick(kind: 'webdav' | 'telegram' | 'feishu' | 'virtual') {
  showNewRemote.value = false;
  if (kind === 'webdav') {
    showAddPlace.value = true;
    return;
  }
  if (kind === 'feishu') { reauthorizeFeishu.value = undefined; showFeishuLogin.value = true; return; }
  if (kind === 'telegram') {
    showTelegramLogin.value = true;
    return;
  }
  const name = await askText({ title: i18n.t('virtual.name_prompt') });
  if (name === null) return;
  try {
    const id = await createVirtualPlaceOnly(name);
    if (id) await openPlaceBrowserAt(id);
  } catch (e) {
    state.error = i18n.te(api.errCode(e));
  }
}

/** 设置页里改了语言：立刻加载对应语言包。
 *
 * 不等关闭后再统一应用——用户选完语言却看不到界面变化，
 * 无法确认自己选对了。
 */
async function onSettingsLang(pref) {
  await applyLanguage(pref);
}

/** 设置页关闭：重新应用配置。
 *
 * 不这样的话，改了自动锁定超时要等重启才生效——用户会以为没保存住。
 */
async function onSettingsClose() {
  showSettings.value = false;
  await applySettings();
}

/** 安全页「立即锁定」：关掉设置弹窗，再走统一锁定收尾（关预览、清会话）。 */
async function onSettingsLock() {
  showSettings.value = false;
  await doLock();
  await applySettings();
}

/** 设备页「管理」：关掉设置弹窗、打开完整设备面板，并让本页改动即时生效。 */
function onSettingsDevices() {
  showSettings.value = false;
  showDevices.value = true;
  applySettings();
}

/** 移动端设置底栏「远程」：关设置、进远程位置，并让本页改动即时生效。 */
function onSettingsPlaces() {
  showSettings.value = false;
  applySettings();
  onPlacesEntry();
}

const showEncrypt = ref(false);
const showRestore = ref(false);
/** 密码管理的目标条目；null 表示对话框关着。
 *
 * 存条目本身而不是一个布尔量：对话框要显示改的是哪个文件，
 * 而「当前选中项」在对话框打开期间可能被别处改掉。
 */
const keyTarget = ref(null);
/** 密码管理的错误单独存，与解锁框的 error 分开。 */
const keyError = ref('');
const keyErrorFiles = ref([]);
const showUnlock = ref(false);
/** 密码管理器选择器及其用途。候选摘要不含密码。 */
const showPasswordManager = ref(false);
const passwordManagerPurpose = ref<'unlock' | 'encrypt'>('unlock');
const passwordManagerStatus = ref<PasswordManagerStatus | null>(null);
const passwordManagerEntries = ref<PasswordManagerCredential[]>([]);
const passwordManagerBusy = ref(false);
const passwordManagerError = ref('');
/** 加密对话框选中的后端候选；只有 UUID 和显示字段。 */
const encryptCredential = ref<PasswordManagerCredential | null>(null);
const showDevices = ref(false);
const unlockError = ref('');
const previewEntry = ref(null);

/** 远端预览目标。与本机预览分开存：两者的对象结构不同，
 * 混在一个 ref 里迟早会出现「用本机的字段去读远端对象」。 */
const remotePreview = ref(null);
/** 容器内文件的预览目标。
 *
 * 与明文预览分开存：URL 前缀不同（`/citem/` 要密钥，`/plain/` 不要），
 * 而且这个不能给「用外部应用打开」——那需要磁盘上的一个真实文件，
 * 容器内的条目没有。混在一起就会出现一个点了没反应的按钮。
 */
const citemPreview = ref(null);
/** 当前密码框是给远端用的还是本机用的。 */
const unlockForRemote = ref(false);
/** 未加密文件的预览目标。
 *
 * 与加密文件的 `previewEntry` 分开存：后者要走 `state.known` 查
 * 媒体元信息，而明文文件根本没有那份数据。混在一起会写出
 * 「用加密文件的字段去读明文对象」这类必然出错的代码。
 */
const plainPreview = ref(null);

/** 云盘（远程位置）文件的预览目标。
 *
 * `id` 是后端 remotePlaceOpen 颁发的播放 token（pf{n}），不是文件 id；
 * 预览组件据此拼 `/pfile/<token>`。关闭时必须 remotePlaceClose 释放句柄，
 * 否则后端来源表会一直挂着这个文件（密文缓存仍保留，那是刻意的）。
 */
const placePreview = ref(null);

/** 在云盘里双击/单击一个已解锁的加密文件：向后端换播放令牌再预览。
 *
 * 三态分开处理：拿到 token 才弹预览；`unlocked:false`（密码不在当前会话）
 * 与 `not_encrypted`（根本不是 omy）给不同提示，不能笼统报「打不开」。
 */
async function onOpenPlace(f) {
  // 打开播放必须知道密文总大小（Range 边界、片尾判断都靠它）。
  // 目录不会走到这里；文件大小缺失说明 PROPFIND 信息不全，直接提示而非
  // 给后端传 null 造成参数反序列化失败。
  const size = Number(f.size);
  if (!Number.isFinite(size) || size <= 0) {
    state.error = i18n.t('rplace.open_failed');
    return;
  }
  // 虚拟位置里的引用：**原地预览**——不切走当前虚拟位置，按引用记的源坐标
  // (source_place, source_file) 委托真实位置打开。缓存 key 用源坐标，与直接在
  // 真实位置打开同一文件完全相同，命中已下的块、不重复下载。
  // 源三态：missing/locked 不弹空预览，给对应提示（locked 时引导去解锁源位置）。
  let openPlace = state.remotePlace;
  let openId = f.id;
  if (f.is_ref) {
    if (f.source_state === 'missing') {
      state.error = i18n.t('virtual.source_missing');
      return;
    }
    if (f.source_state === 'locked') {
      state.error = i18n.t('virtual.source_locked');
      return;
    }
    if (!f.source_place || !f.source_file) {
      state.error = i18n.t('virtual.source_missing');
      return;
    }
    openPlace = f.source_place;
    openId = f.source_file;
  }
  try {
    // 名字要一起传：普通文件的 MIME 靠它推，而 Telegram 的 id
    // （tg:<对话>:<消息>）里没有扩展名
    const r = await api.remotePlaceOpen(
      openPlace, openId, size, f.real_name || f.name, f.name);
    if (r.token) {
      placePreview.value = {
        id: r.token,
        name: r.name || f.real_name || f.name,
        kind: r.kind || 'other',
        mime: r.mime || '',
        isEncrypted: !r.not_encrypted,
        placeId: openPlace,
        remotePath: openId,
        remoteSize: size,
        externalAvailable: state.storage.mode !== 'not-applicable'
          && state.remotePlaces.find((p) => p.id === openPlace)?.kind === 'webdav',
        editable: state.storage.mode !== 'not-applicable'
          && state.remotePlaces.find((p) => p.id === openPlace)?.kind === 'webdav'
          && !!state.remotePlaces.find((p) => p.id === openPlace)?.caps?.write,
      };
      return;
    }
    // 走到这里说明没拿到 token。普通文件现在也会有 token，
    // 所以 not_encrypted 已不再是「打不开」的理由——真到这一步
    // 多半是后端登记失败
    state.error = r.not_encrypted
      ? i18n.t('rplace.open_failed')
      : i18n.t('rplace.err_locked');
  } catch (e) {
    state.error = i18n.te(api.errCode(e), i18n.t('rplace.open_failed'));
  }
}

/** 把当前 WebDAV 文件交给其它应用。只读与可编辑必须走两个明确入口。 */
async function onPlaceExternal(editable: boolean) {
  const file = placePreview.value;
  if (!file?.placeId || !file.remotePath) return;
  try {
    const result = await api.externalEditOpen({
      placeId: file.placeId,
      path: file.remotePath,
      name: file.name,
      mime: file.mime || 'application/octet-stream',
      editable,
    });
    setNotice(
      result.pending_sync
        ? i18n.t('rplace.external_pending')
        : i18n.t(editable ? 'rplace.external_edit_opened' : 'rplace.external_read_opened'),
    );
  } catch (e) {
    state.error = i18n.te(api.errCode(e), i18n.t('rplace.open_failed'));
  }
}
/** 关闭云盘预览：先释放后端来源句柄，再清前端目标。 */
async function onClosePlacePreview() {
  const token = placePreview.value?.id;
  placePreview.value = null;
  if (token) {
    try {
      await api.remotePlaceClose(token);
    } catch {
      // 释放失败不影响关闭：锁定时后端会统一清句柄
    }
  }
}

/** 退出云盘视图回本地：先关掉可能开着的云盘预览（含释放句柄）。 */
async function onClosePlaceBrowser() {
  if (placePreview.value) await onClosePlacePreview();
  closePlaceBrowser();
}

/** 侧栏/底部「远程」入口：打开云盘浏览器（位置列表或当前位置）。 */
async function onPlacesEntry() {
  await openPlaceBrowser();
}

/** 预览目标的完整信息（含媒体元数据）。 */
const previewFile = computed(() => {
  const e = previewEntry.value;
  if (!e || !e.entry_id) return null;
  const meta = state.known[e.path];
  if (!meta || !meta.unlocked) return null;
  return meta;
});

/** 双击一个条目。 */
async function onOpen(entry) {
  // 容器内的条目：目录在容器里往下走，文件走容器专用的预览 URL。
  // 这一支必须在最前面——下面几支都以「有磁盘路径」为前提
  if (entry.in_container) {
    if (entry.is_dir) {
      enterContainerDir(entry.path);
      return;
    }
    openContainerItem(entry);
    return;
  }
  if (entry.is_dir) {
    await navigate(entry.path);
    return;
  }
  if (!entry.is_encrypted) {
    await openPlain(entry);
    return;
  }
  if (entry.unlocked && entry.entry_id) {
    // 容器是一整个文件夹，载荷为多个文件拼接。当成单个文件预览
    // 只会得到一堆首尾相接的字节，所以先分流出去——像进普通文件夹
    // 那样进入它，而不是弹一个另一套交互的面板
    await openUnlocked(entry);
    return;
  }
  // 锁着：先看看会话里是不是已经有能开它的密钥
  const probe = await api.probeOne(entry.path).catch(() => null);
  if (probe?.unlocked) {
    // 会话里有密钥但列表还没刷新，刷一下再开
    await tryRefreshThenPreview(entry);
    return;
  }
  unlockError.value = '';
  refreshDeviceKey();
  // 记下用户想打开的是哪个：解锁成功后直接打开它。原来解锁完对话框一关就
  // 停在列表上，文件只是换成了真名，用户还得再双击一次
  pendingOpen.value = entry;
  showUnlock.value = true;
}

/** 解锁对话框是因为双击哪个锁定条目弹出的；null 表示不是从双击来的。 */
const pendingOpen = ref(null);

/** 顶栏「密码」胶囊打开解锁框：不是从双击来的，解锁后不自动打开任何东西。 */
function openQuickUnlock() {
  pendingOpen.value = null;
  unlockError.value = '';
  showUnlock.value = true;
}

/** 本地解锁成功后的收尾：打开当初双击的那个条目（若它确实被这次解开了）。 */
async function afterLocalUnlock() {
  const target = pendingOpen.value;
  pendingOpen.value = null;
  if (!target) return;
  const fresh = state.entries.find((e) => e.path === target.path);
  // 输入的密码可能解开了同目录的别的文件、却不是这一个：那就不打开，
  // 列表上它仍是锁定，用户看得出来
  if (fresh?.unlocked && fresh.entry_id) await openUnlocked(fresh);
}

/** 打开一个未加密文件。
 *
 * 能在应用内看的就内嵌预览，其余交给系统默认程序——这是普通文件
 * 管理器的行为，用户对它有稳定预期。
 */
async function openPlain(entry) {
  if (!entry.token) return;
  galleryPath.value = entry.path;

  // preview 由后端算好（`mime.rs`），前端不再按后缀猜。
  // 判定规则会随浏览器支持情况变化，散在两处早晚不一致
  if (entry.preview && entry.preview !== 'other') {
    plainPreview.value = {
      id: entry.token,
      name: entry.name,
      kind: entry.preview,
      mime: entry.mime,
    };
    return;
  }
  await openWithSystem(entry);
}

/** 预览容器内的一个文件。
 *
 * 与容器外的文件走**同一个** PreviewOverlay：加密文件、远端文件、
 * 磁盘明文、容器内文件四种来源共用一个组件，差别只有 URL 前缀。
 * 这样「容器里的视频能不能拖进度条」不可能与容器外不一致。
 *
 * 应用内看不了的类型（PDF、压缩包…）会落到预览层的兜底分支，显示
 * 「此格式无法在应用内预览」。这里**不能**退回「用系统程序打开」——
 * 那要求磁盘上有个真实文件，而容器内的条目只是载荷里的一段区间；
 * 真要支持得先解出一个临时文件，那正是本项目要避免的明文落盘。
 */
function openContainerItem(entry) {
  if (!entry.token) {
    state.error = i18n.te('container_failed');
    return;
  }
  galleryPath.value = entry.path;
  citemPreview.value = {
    id: entry.token,
    name: entry.name,
    kind: entry.preview,
    mime: entry.mime,
  };
}

async function openPreview(entry) {
  galleryPath.value = entry.path;
  previewEntry.value = entry;
  // 媒体元信息按需补：预览时才需要 tier / 时长 / 尺寸
  if (entry.entry_id) {
    const updated = await enrich(entry.entry_id);
    if (updated) state.known[entry.path] = updated;
  }
}

/* ---------------- 相册式翻看 ----------------
 *
 * 预览里左右切换同一目录（或同一加密文件夹层级）的上一个 / 下一个可预览
 * 文件。顺序与列表一致；目录、看不了的类型、锁着的加密文件、加密文件夹
 * 本身都跳过——它们点开也不是「看下一张」。 */

/** 当前预览对应的列表条目路径（本地明文、加密文件、容器内条目共用）。 */
const galleryPath = ref<string | null>(null);

function isGalleryItem(e) {
  if (e.is_dir) return false;
  if (e.in_container) return !!e.token && !!e.preview && e.preview !== 'other';
  if (e.is_encrypted) return !!e.unlocked && !!e.entry_id && !e.is_container;
  return !!e.token && !!e.preview && e.preview !== 'other';
}

const galleryItems = computed(() => visibleEntries.value.filter(isGalleryItem));
const galleryIndex = computed(() =>
  galleryItems.value.findIndex((e) => e.path === galleryPath.value),
);
const galleryHasPrev = computed(() => galleryIndex.value > 0);
const galleryHasNext = computed(
  () => galleryIndex.value >= 0 && galleryIndex.value < galleryItems.value.length - 1,
);

/** 切到相邻的一个：先关掉当前的本地预览，再按正常的「打开」流程打开。 */
async function galleryStep(delta: number) {
  const next = galleryItems.value[galleryIndex.value + delta];
  if (!next) return;
  previewEntry.value = null;
  plainPreview.value = null;
  citemPreview.value = null;
  await onOpen(next);
}

async function tryRefreshThenPreview(entry) {
  await reload();
  const fresh = state.entries.find((e) => e.path === entry.path);
  if (fresh?.unlocked) await openUnlocked(fresh);
}

/** 打开一个已解锁的加密条目：加密文件夹（容器）进入，单个文件预览。
 *
 * 两处调用（双击已解锁条目、刷新后再打开）必须共用这一个分流：
 * 原来刷新那条路径直接预览，加密文件夹被当成单个文件，
 * 预览出来的是一堆首尾相接的字节。 */
async function openUnlocked(entry) {
  if (entry.is_container) {
    await enterContainer(entry);
    return;
  }
  await openPreview(entry);
}

async function onRestoreSubmit(opts) {
  const r = await restoreSelected(opts);
  // 只在完全成功时关闭。部分失败（典型是 target_exists）时留着对话框，
  // 用户勾一下「覆盖」或换个目录就能重试——关掉的话他得从选文件重来
  if (r && !r.failed.length) showRestore.value = false;
}

async function onEncryptSubmit(opts) {
  const r = await encryptSelected(opts);
  if (r) {
    showEncrypt.value = false;
    encryptCredential.value = null;
    await api.passwordManagerClear().catch(() => {});
  } else if (opts.password_manager_credential_id) {
    // 后端无论成功失败都会消费秘密 handle；保留它只会让“重试”稳定报过期。
    encryptCredential.value = null;
    await api.passwordManagerClear().catch(() => {});
  }
}

async function refreshPasswordManagerStatus() {
  try {
    passwordManagerStatus.value = await api.passwordManagerStatus();
  } catch (e) {
    passwordManagerStatus.value = null;
    passwordManagerError.value = i18n.te(api.errCode(e));
  }
}

async function refreshPasswordManagerEntries() {
  passwordManagerBusy.value = true;
  passwordManagerError.value = '';
  try {
    passwordManagerEntries.value = await api.passwordManagerList();
    // Android Credential Manager 自己已经完成了 provider 与条目的选择，Rust
    // 只会返回那一条；再让用户在 omy 里点一次是重复确认。桌面 get-logins
    // 可能返回多条，仍由本对话框选择。
    if (
      passwordManagerStatus.value?.provider === 'android_credential_manager' &&
      passwordManagerEntries.value.length === 1
    ) {
      await selectPasswordManagerKey(passwordManagerEntries.value[0]);
    }
  } catch (e) {
    passwordManagerEntries.value = [];
    const code = api.errCode(e);
    if (code !== 'password_manager_not_found') passwordManagerError.value = i18n.te(code);
  } finally {
    passwordManagerBusy.value = false;
  }
}

async function retryPasswordManager() {
  passwordManagerError.value = '';
  await refreshPasswordManagerStatus();
  if (passwordManagerStatus.value?.associated) await refreshPasswordManagerEntries();
}

async function openPasswordManager(purpose: 'unlock' | 'encrypt') {
  passwordManagerPurpose.value = purpose;
  passwordManagerEntries.value = [];
  passwordManagerError.value = '';
  showPasswordManager.value = true;
  await refreshPasswordManagerStatus();
  if (passwordManagerStatus.value?.associated) await refreshPasswordManagerEntries();
}

async function connectPasswordManager() {
  passwordManagerBusy.value = true;
  passwordManagerError.value = '';
  try {
    passwordManagerStatus.value = await api.passwordManagerConnect();
    await refreshPasswordManagerEntries();
  } catch (e) {
    passwordManagerError.value = i18n.te(api.errCode(e));
    await refreshPasswordManagerStatus();
  } finally {
    passwordManagerBusy.value = false;
  }
}

async function forgetPasswordManager() {
  passwordManagerBusy.value = true;
  passwordManagerError.value = '';
  try {
    await api.passwordManagerForget();
    passwordManagerEntries.value = [];
    await refreshPasswordManagerStatus();
  } catch (e) {
    passwordManagerError.value = i18n.te(api.errCode(e));
  } finally {
    passwordManagerBusy.value = false;
  }
}

async function generatePasswordManagerKey(label: string) {
  passwordManagerBusy.value = true;
  passwordManagerError.value = '';
  try {
    const entry = await api.passwordManagerGenerate(label);
    encryptCredential.value = entry;
    showPasswordManager.value = false;
  } catch (e) {
    passwordManagerError.value = i18n.te(api.errCode(e));
  } finally {
    passwordManagerBusy.value = false;
  }
}

async function selectPasswordManagerKey(entry: PasswordManagerCredential) {
  if (passwordManagerPurpose.value === 'encrypt') {
    encryptCredential.value = entry;
    showPasswordManager.value = false;
    return;
  }
  const ok = await tryPasswordManagerUnlock(entry.id);
  if (ok) {
    showPasswordManager.value = false;
    showUnlock.value = false;
    unlockError.value = '';
    passwordManagerEntries.value = [];
    await api.passwordManagerClear().catch(() => {});
    await afterLocalUnlock();
  } else {
    passwordManagerError.value = state.error;
    state.error = '';
  }
}

async function closePasswordManager() {
  showPasswordManager.value = false;
  passwordManagerEntries.value = [];
  await api.passwordManagerClear().catch(() => {});
}

function openEncryptDialog() {
  encryptCredential.value = null;
  showEncrypt.value = true;
  void refreshPasswordManagerStatus();
}

async function closeEncryptDialog() {
  showEncrypt.value = false;
  encryptCredential.value = null;
  await api.passwordManagerClear().catch(() => {});
}

/** 查询槽位清单。交给对话框自己处理失败——用户可能只是密码还没打完。 */
function onQuerySlots(path, password) {
  return api.listSlots(path, password);
}

/**
 * 精确删除一个槽位。
 *
 * 与 onKeySubmit 分开：它删完不关对话框——用户往往要连删几个，
 * 每删一个就关掉再重开一遍太难用。
 */
async function onRemoveSlot({ path, current, slotIndex, kind }) {
  const label = i18n.t(`keymgmt.slot_kind_${kind}`);
  const sure = await askConfirm({
    title: i18n.t('keymgmt.slot_remove_confirm', { index: slotIndex, kind: label }),
    danger: true,
  });
  if (!sure) return;
  keyError.value = '';
  keyErrorFiles.value = [];
  const ok = await manageKey({
    path,
    action: 'remove',
    current,
    next: '',
    slot_index: slotIndex,
  });
  if (ok) {
    setNotice(i18n.t('keymgmt.ok_remove_slot'));
  } else {
    keyError.value = state.error;
    // 文件夹里有几个没改成时，要让用户看到是哪几个才能处理
    keyErrorFiles.value = state.errorDetails;
    // 错误已经显示在对话框里，不要再占用底部提示条重复一遍
    state.error = '';
  }
}

async function onKeySubmit(req) {
  const r = await manageKey(req);
  if (r) {
    keyTarget.value = null;
    keyError.value = '';
  } else {
    keyError.value = state.error;
    // 部分失败时后端会带上是哪些文件。挂在对话框上而不是底部提示条：
    // 提示条 4 秒后自动消失，用户还没读完就没了
    keyErrorFiles.value = state.errorDetails;
    // 错误已经在对话框里显示，不要再占用底部提示条重复一遍
    state.error = '';
  }
}

/** 关闭密钥对话框。顺手清掉重试上下文——里面存着密码，没有再留的理由。 */
function onKeyCancel() {
  keyTarget.value = null;
  keyErrorFiles.value = [];
  clearRetry();
}

/** 只重试上次失败的那些文件。 */
async function onKeyRetry() {
  const r = await retryKeyFiles();
  // 全成了才关对话框。仍有失败就留着，让用户看清还剩哪些——
  // 关掉的话那份清单就没了，用户只能重新走一遍整个操作才知道
  if (r) {
    keyTarget.value = null;
    keyError.value = '';
    keyErrorFiles.value = [];
    return;
  }
  // 失败时两个都要更新。只更新清单的话，对话框里显示的还是**上一次**的
  // 错误文案，而清单已经换成这次的——界面上出现「有错误、但没有失败
  // 文件」这种自相矛盾的状态，用户完全判断不出这次重试到底怎么了
  keyError.value = state.error;
  keyErrorFiles.value = state.errorDetails;
  // 错误已经在对话框里显示，不要再占用底部提示条重复一遍
  state.error = '';
}

/* ---------------- 恢复码 ---------------- */

/**
 * 恢复码对话框状态。null 表示没开。
 *
 * 结构 { entry, mode, words, mayHaveEvicted }。words 放在这里而不是
 * 组件内部，是为了让「关闭对话框」这一个动作就能确保词从内存消失——
 * 组件卸载时状态跟着没，不依赖组件自己记得清理。
 */
const recoveryDlg = ref(null);
const recoveryError = ref('');

/** 生成恢复码。 */
async function onRecoveryGenerate(req) {
  recoveryError.value = '';
  const r = await generateRecovery(req);
  if (!r) {
    recoveryError.value = state.error;
    state.error = '';
    return;
  }
  // 切到「抄写」态，同一个对话框继续用：换一个框会让用户以为操作
  // 已经结束、词只是附带信息，而这恰恰是最需要他停下来的一步
  recoveryDlg.value = {
    ...recoveryDlg.value,
    words: r.words,
    mayHaveEvicted: r.may_have_evicted,
  };
}

/** 用恢复码重设密码。 */
async function onRecoveryRestore(req) {
  recoveryError.value = '';
  const r = await restoreWithRecovery(req);
  if (!r) {
    recoveryError.value = state.error;
    state.error = '';
    return;
  }
  recoveryDlg.value = null;
  setNotice(i18n.t('recovery.restored_toast'));
  await reload();
}

/** 关闭恢复码对话框。
 *
 * 生成态下关闭要额外提示一句：词到此为止，不会再出现。这是唯一
 * 一处「关掉窗口就丢东西」的地方，沉默关闭太容易让人以为还能找回。
 */
function onRecoveryClose() {
  const hadWords = recoveryDlg.value?.words?.length > 0;
  recoveryDlg.value = null;
  recoveryError.value = '';
  if (hadWords) setNotice(i18n.t('recovery.generated_toast'));
}

/* ---------------- 右键菜单 ---------------- */

/** 命名对话框：null 表示没开，否则 { mode, initial, path }。 */
const nameDlg = ref(null);

function onEntryMenu(payload) {
  openContextMenu(payload);
}

/** 移动端底部弹层的标题：多选时说数量，单选时说名字。
 *  锁定的加密文件不显示磁盘名（那是一串无意义的随机名），用占位名，
 *  与卡片上的显示保持一致，避免在菜单里泄露比卡片更多的信息。 */
const ctxTitle = computed(() => {
  const e = ctxMenu.entry;
  if (!e) return '';
  if (state.selected.length > 1) return i18n.tn('status.selected', state.selected.length);
  if (e.is_encrypted && !e.unlocked) return i18n.t('file.locked_name');
  return e.real_name || e.name || '';
});

/** 菜单项被点。
 *
 * 先关菜单再执行：删除会触发 reload，列表重排后菜单会悬在一个已经不存在
 * 的条目上方。
 */
async function onCtxPick(key) {
  const entry = ctxMenu.entry;
  closeContextMenu();
  if (!entry) return;

  switch (key) {
    case 'open':
      await onOpen(entry);
      break;
    case 'open-with':
      await openWithSystem(entry, true);
      break;
    case 'encrypt':
      openEncryptDialog();
      break;
    case 'restore':
      showRestore.value = true;
      break;
    case 'manage-key':
      keyError.value = '';
      keyTarget.value = keyManageable.value;
      break;
    case 'recovery-generate':
      recoveryError.value = '';
      recoveryDlg.value = {
        entry: recoveryGeneratable.value,
        mode: 'generate',
        words: [],
        mayHaveEvicted: false,
      };
      break;
    case 'recovery-restore':
      recoveryError.value = '';
      recoveryDlg.value = {
        entry: recoveryUsable.value,
        mode: 'restore',
        words: [],
        mayHaveEvicted: false,
      };
      break;
    case 'rename':
      nameDlg.value = { mode: 'rename', initial: entry.name, path: entry.path };
      break;
    case 'newfolder':
      nameDlg.value = { mode: 'newfolder', initial: '', path: '' };
      break;
    case 'trash':
      await deleteSelection(false);
      break;
    case 'delete':
      await deleteSelection(true);
      break;
    case 'upload-to': {
      const entries = state.selected
        .map((path) => state.entries.find((item) => item.path === path))
        .filter(Boolean);
      openUploadToLocal(entries);
      break;
    }
    case 'reveal':
      await revealEntry(entry);
      break;
    default:
      break;
  }
}

/** 删除当前选择。右键菜单与手机多选操作条共用。
 *
 * 永久删除不进回收站、无法撤销，必须先确认。回收站那一项不问：它可以还原，
 * 每次都问会把用户训练成闭眼点「确定」，反而让这里的确认失去作用。 */
async function deleteSelection(permanent: boolean) {
  if (!permanent) {
    await doDelete(true);
    return;
  }
  const n = state.selected.length;
  const sure = await askConfirm({
    title: i18n.tn('ctx.delete_confirm_title', n),
    message: i18n.t('ctx.delete_confirm_msg'),
    confirmLabel: i18n.t('ctx.delete'),
    danger: true,
  });
  if (sure) await doDelete(false);
}

/** 多选操作条的「删除」：有回收站就移到回收站，没有（Android）就走带确认的永久删除。 */
async function onDeleteSelected() {
  await deleteSelection(!trashSupported);
}

/** 多选操作条的「更多」：对整批选择打开完整菜单（底部弹层）。 */
function onSelectionMore() {
  const first = state.entries.find((e) => state.selected.includes(e.path));
  if (first) openContextMenu({ entry: first, x: 0, y: 0 });
}

async function onNameSubmit(name) {
  const d = nameDlg.value;
  if (!d) return;
  const ok =
    d.mode === 'rename' ? await doRename(d.path, name) : await doCreateFolder(name);
  // 失败时保留对话框：名字冲突或非法时用户要改的正是这个输入框，
  // 关掉他得从右键菜单重新走一遍
  if (ok) nameDlg.value = null;
}

async function onUnlockSubmit({ password }) {
  const ok = unlockForRemote.value
    ? await tryUnlockRemote(password)
    : await tryUnlock(password);
  if (ok) {
    const wasRemote = unlockForRemote.value;
    showUnlock.value = false;
    unlockForRemote.value = false;
    unlockError.value = '';
    if (!wasRemote) await afterLocalUnlock();
  } else {
    unlockError.value = state.error;
    // 错误已在对话框里显示，不用再占用底部提示条
    state.error = '';
  }
}

async function onPick() {
  // 不能静默吞错误：Android 上要先有「所有文件访问权限」、系统选择器也可能
  // 选到不在本机存储上的位置（云盘），后端会返回对应的错误码。吞掉的话
  // 点了完全没反应，用户只会以为按钮坏了
  let dir = null;
  try {
    dir = await api.pickFolder(i18n.t('nav.pick_folder'));
  } catch (e) {
    state.error = i18n.te(api.errCode(e));
    return;
  }
  if (dir) {
    // 同上：用户挑了个本地文件夹，就该落到本地视图，不能把它载入到一个
    // 被整屏视图盖住的地方。用 leaveOverlays 而不是只关云盘：
    // 传输管理页同样是整屏覆盖的，漏掉它就会「挑完目录界面不动」
    leaveOverlays();
    await navigate(dir);
  }
}

async function doLock() {
  permissionDialog.value = null;
  closeDecryptedViews();
  // 断开远端由**后端**的 lock 负责，这里不再重复调用。
  // 早先版本在这里调 disconnectRemote()，实测发现绕过这段前端代码
  // 的调用会留下活连接——保证放在后端才成立，放在这里只是碰巧生效。
  await lock();
}

/** 后端锁定（自动锁定或其它入口）之后的界面收尾。与 doLock 共用同一套关闭逻辑。 */
async function onSessionLocked() {
  closeDecryptedViews();
  await applyLockedState();
}

/** 关掉所有显示解密内容的浮层。锁定的两条路径（主动 / 后端事件）都要走这里。 */
function closeDecryptedViews() {
  permissionDialog.value = null;
  previewEntry.value = null;
  remotePreview.value = null;
  // 明文预览也要关：后端 lock 会清空 token 表，
  // 留着的话画面会突然变成加载失败，很莫名其妙
  plainPreview.value = null;
  // 容器内文件的预览同样要关，理由更强：那是解密出来的内容。
  // 容器视图本身由 store 的 lock() 与一道 watch 一起收掉
  citemPreview.value = null;
  // 云盘播放预览同样要关：后端 lock 已清空远程来源句柄，留着只会 403。
  // 云盘目录浏览本身保留——锁定后仍可看目录，只是文件显示为锁定、点不开
  placePreview.value = null;
  showDevices.value = false;
  // 密码管理、恢复码、解锁框里可能还摆着明文密码或恢复词，一并关掉
  keyTarget.value = null;
  recoveryDlg.value = null;
  showUnlock.value = false;
  showPasswordManager.value = false;
  passwordManagerEntries.value = [];
  encryptCredential.value = null;
  // 加密框里是刚输的新密码，而且锁定会清空选择，它也没有可加密的对象了
  showEncrypt.value = false;
  showRestore.value = false;
  nameDlg.value = null;
  pendingOpen.value = null;
}

/** 从设备面板发起连接。 */
async function onConnectRemote({ fingerprint, addr }) {
  showDevices.value = false;
  await connectRemote(fingerprint, addr);
}

/** 双击一个远端文件。锁着的不给开——预览需要密钥。 */
function onOpenRemote(f) {
  if (f.unlocked) remotePreview.value = f;
}

/** 在云盘位置里双击了一个锁着的 omy 文件：弹解锁框。
 *
 * 复用本地那一套 UnlockDialog，不另做一个。走 tryUnlock 而不是
 * tryUnlockRemote——后者是给局域网对端视图用的，云盘位置由
 * tryUnlock 内部分流到 tryUnlockRemotePlace。
 */
function onRemotePlaceUnlock() {
  pendingOpen.value = null;
  unlockForRemote.value = false;
  unlockError.value = '';
  refreshDeviceKey();
  showUnlock.value = true;
}

/** 在远端视图里点「试密码」。 */
function onRemoteUnlock() {
  pendingOpen.value = null;
  unlockForRemote.value = true;
  unlockError.value = '';
  refreshDeviceKey();
  showUnlock.value = true;
}

/** 关掉设备面板时刷新概览：面板里可能配了新设备或开了共享。 */
async function onDevicePanelClose() {
  showDevices.value = false;
  await refreshDeviceOverview();
}

/** 预览层里点「用外部应用打开」。 */
async function onPlainExternal() {
  const cur = state.entries.find((e) => e.token === plainPreview.value?.id);
  plainPreview.value = null;
  if (cur) await openWithSystem(cur, true);
}

/**
 * 当前位置能不能用 Windows Hello 免密解锁。
 *
 * 两个条件同时成立才为 true：这台电脑支持、这个库已启用。缺一个就不显示
 * 按钮——摆一个点了就报错的按钮比没有更糟。
 */
const deviceKeyReady = ref(false);

/**
 * 刷新免密解锁的可用状态。
 *
 * 在弹出解锁对话框之前查，而不是进目录就查：后者会在每次切目录时多一次
 * 无用的 IO，而这个状态只在要解锁的那一刻才有意义。
 */
async function refreshDeviceKey() {
  deviceKeyReady.value = false;
  if (!state.cwd) return;
  try {
    const s = await api.deviceKeyStatus(state.cwd);
    deviceKeyReady.value = s.available && s.enrolled;
  } catch {
    // 查不到就当不可用。不弹错：用户只是想解锁，
    // 「免密解锁状态查询失败」这种话对他没有意义
    deviceKeyReady.value = false;
  }
}

async function onDeviceUnlock() {
  const ok = await tryDeviceUnlock();
  if (ok) {
    showUnlock.value = false;
    unlockError.value = '';
    await afterLocalUnlock();
  } else {
    unlockError.value = state.error;
    // 错误已在对话框里显示，不用再占用底部提示条
    state.error = '';
  }
}

function onUnlockCancel() {
  showUnlock.value = false;
  unlockForRemote.value = false;
  pendingOpen.value = null;
}

/** Android 返回键与桌面 Esc 只处理最上层；返回 true 才阻止 Activity 退出。
 *
 * Esc 只关浮层，不做页面级后退（返回上级目录、退出远程位置）：
 * 桌面用户按 Esc 是想关掉眼前的东西，不是想离开当前目录。 */
function onAndroidBack(source: BackSource = 'back') {
  if (ctxMenu.entry) { closeContextMenu(); return true; }
  // SettingsDialog 自己先处理二级页；到这里时只剩关闭整个设置。
  if (showSettings.value) { void onSettingsClose(); return true; }
  if (placePreview.value) { void onClosePlacePreview(); return true; }
  if (previewEntry.value) { previewEntry.value = null; return true; }
  if (remotePreview.value) { remotePreview.value = null; return true; }
  if (plainPreview.value) { plainPreview.value = null; return true; }
  if (citemPreview.value) { citemPreview.value = null; return true; }
  if (showTelegramLogin.value) { showTelegramLogin.value = false; return true; }
  if (showFeishuLogin.value) { showFeishuLogin.value = false; return true; }
  if (showAddPlace.value) { showAddPlace.value = false; return true; }
  if (state.editPlaceFor) { state.editPlaceFor = null; return true; }
  if (showNewRemote.value) { showNewRemote.value = false; return true; }
  if (showDevices.value) { void onDevicePanelClose(); return true; }
  if (showPasswordManager.value) { void closePasswordManager(); return true; }
  if (showUnlock.value) { onUnlockCancel(); return true; }
  if (showEncrypt.value) { void closeEncryptDialog(); return true; }
  if (showRestore.value) { showRestore.value = false; return true; }
  if (keyTarget.value) { onKeyCancel(); return true; }
  if (recoveryDlg.value) { onRecoveryClose(); return true; }
  if (nameDlg.value) { nameDlg.value = null; return true; }
  if (state.addToVirtual) { state.addToVirtual = null; return true; }
  if (state.uploadTo) { state.uploadTo = null; return true; }
  if (state.telegramForward) { state.telegramForward = null; return true; }
  if (state.telegramCacheAll) { state.telegramCacheAll = null; return true; }
  if (state.telegramAdvancedSearch) { state.telegramAdvancedSearch = null; return true; }
  if (state.tgEncryptFor) { cancelTgEncrypt(); return true; }
  if (state.tgUnlockFor) { cancelTgUnlock(); return true; }
  if (state.vEncryptFor) { cancelVirtualEncrypt(); return true; }
  if (state.vUnlockFor) { cancelVirtualUnlock(); return true; }
  if (state.transfersOpen) { closeTransfers(); return true; }
  if (source === 'escape') return false;
  if (state.placeBrowserOpen) {
    if (state.remotePlace) void remoteGoUp();
    else closePlaceBrowser();
    return true;
  }
  if (state.remoteMode) { void disconnectRemote(); return true; }
  // 本地容器或子目录逐级返回；真正处于应用起点时才交给 Activity 退出。
  if (canGoUp.value) { void goUp(); return true; }
  return false;
}

const unregisterAndroidBack = registerMobileBack(onAndroidBack);

function onKey(e) {
  // Esc 关最上层浮层。已被输入框等自己处理过的（defaultPrevented）不再分发，
  // 否则一次 Esc 会连关两层
  if (e.key === 'Escape' && !e.defaultPrevented) {
    if (dispatchBack('escape')) e.preventDefault();
    return;
  }
  const mod = e.ctrlKey || e.metaKey;
  // 按 toLowerCase 比较：开着大写锁定时 e.key 是 'L' / 'A'
  const key = typeof e.key === 'string' ? e.key.toLowerCase() : '';
  // Ctrl/Cmd+L 锁定（文档 §8）
  if (mod && key === 'l') {
    e.preventDefault();
    if (state.credentials > 0) doLock();
    return;
  }
  // Ctrl/Cmd+A 全选：只在本地文件列表就是最上层时生效。
  // 原来只排除了加密文件预览——开着明文预览、任何对话框、远程位置或传输页时
  // 按 Ctrl+A，会把**看不见的**本地列表整个选中，随后的删除就作用在它们身上
  if (mod && key === 'a') {
    if (isEditable(document.activeElement)) return;
    if (!localListOnTop()) return;
    e.preventDefault();
    selectAll();
    return;
  }
  onListKey(e);
}

/** 桌面键盘操作本地列表：方向键移动当前项（Shift 扩展选择），Enter 打开，
 *  Delete 移到回收站（Shift+Delete 永久删除，带确认），F2 重命名。
 *
 * 原来只能用鼠标：选中、打开、删除、改名全要点，键盘用户无从下手。
 * 只在本地列表位于最上层、焦点不在输入框时生效。 */
function onListKey(e: KeyboardEvent) {
  // 已被聚焦的卡片 / 行自己处理过（它们的 Enter 会打开自己），不再重复处理
  if (e.defaultPrevented) return;
  if (isMobile.value || e.ctrlKey || e.metaKey || e.altKey) return;
  if (isEditable(document.activeElement) || !localListOnTop()) return;
  const k = e.key;
  if (k === 'ArrowDown' || k === 'ArrowUp' || k === 'ArrowLeft' || k === 'ArrowRight') {
    const cols = state.view === 'grid' ? gridColumns() : 1;
    const delta = k === 'ArrowLeft' ? -1 : k === 'ArrowRight' ? 1 : k === 'ArrowUp' ? -cols : cols;
    // 列表视图左右键不动（没有「左右」可言），留给浏览器
    if (state.view !== 'grid' && (k === 'ArrowLeft' || k === 'ArrowRight')) return;
    e.preventDefault();
    const target = moveSelection(delta, e.shiftKey);
    if (target) {
      document
        .querySelector(`[data-path="${CSS.escape(target)}"]`)
        ?.scrollIntoView({ block: 'nearest' });
    }
    return;
  }
  const current = state.entries.find((x) => x.path === state.selected[state.selected.length - 1])
    || visibleEntries.value.find((x) => x.path === state.selected[state.selected.length - 1]);
  if (!current) return;
  if (k === 'Enter') {
    e.preventDefault();
    void onOpen(current);
  } else if (k === 'Delete') {
    e.preventDefault();
    void deleteSelection(e.shiftKey || !trashSupported);
  } else if (k === 'F2' && state.selected.length === 1 && canRename(current)) {
    e.preventDefault();
    nameDlg.value = { mode: 'rename', initial: current.name, path: current.path };
  }
}

/** 网格视图当前每行几列：数第一行有多少张卡片（与窗口宽度相关，不能写死）。 */
function gridColumns() {
  const cards = [...document.querySelectorAll('.grid > .card')] as HTMLElement[];
  if (!cards.length) return 1;
  const top = cards[0].offsetTop;
  const n = cards.findIndex((c) => c.offsetTop !== top);
  return n < 0 ? cards.length : Math.max(1, n);
}

/** 焦点在可编辑控件里时，快捷键让给浏览器（输入框里 Ctrl+A 是选中文字）。 */
function isEditable(el: Element | null) {
  if (!el) return false;
  const tag = el.tagName;
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT'
    || (el as HTMLElement).isContentEditable;
}

/** 本地文件列表是不是最上层：没有切到别的整屏视图，也没有任何浮层盖着。
 *  浮层按结构类名判断——对话框、预览、菜单、设置都挂在这几个根类上。 */
function localListOnTop() {
  if (state.placeBrowserOpen || state.transfersOpen || state.remoteMode) return false;
  return !document.querySelector('.overlay, .mask, .ctxlayer');
}

/** 回到前台时重查存储权限。
 *
 * 安卓上用户可能在设置里把权限关掉再切回来，也可能是从我们跳出去的
 * 设置页返回。两种情况应用都收不到通知，只能在 resume 时重查。
 *
 * 只在状态**变化**时刷侧栏：每次切前台都无条件重列会让侧栏闪一下，
 * 而绝大多数切换其实什么都没变。
 */
async function onVisible() {
  if (document.visibilityState !== 'visible') return;
  if (state.storage.mode !== 'not-applicable') {
    const before = state.storage.granted;
    await loadStorageAccess();
    if (state.storage.granted !== before) await loadPlaces();
  }
  await syncExternalEdits();
}

/** 等用户决定保留哪一份的外部编辑。点过「稍后」的这次运行里不再弹。 */
const externalConflicts = ref<ExternalConflict[]>([]);
const postponedConflicts = new Set<string>();

async function showExternalConflicts() {
  const all = await api.externalEditConflicts();
  externalConflicts.value = all.filter((c) => !postponedConflicts.has(c.id));
}

function postponeExternalConflicts() {
  for (const c of externalConflicts.value) postponedConflicts.add(c.id);
  externalConflicts.value = [];
  setNotice(i18n.t('rplace.external_conflict'));
}

async function onExternalResolved(id: string) {
  externalConflicts.value = externalConflicts.value.filter((c) => c.id !== id);
  if (state.remotePlace) await reloadRemoteDir();
}

/** 外部编辑器返回时立即补一次；后端仍保留 30 秒定时器兜底。 */
async function syncExternalEdits() {
  try {
    const s = await api.externalEditSyncNow();
    if (s.conflicts > 0) await showExternalConflicts();
    else if (s.synced > 0) {
      setNotice(i18n.t('rplace.external_synced', { count: s.synced }));
      // 远端文件大小、mtime、缩略图与旧播放句柄都可能已变化。先关预览句柄，
      // 再复用带竞态保护的目录刷新入口，避免列表继续展示同步前的数据。
      if (placePreview.value) await onClosePlacePreview();
      if (state.remotePlace) await reloadRemoteDir();
    }
    else if (s.pending > 0 || s.failed > 0) setNotice(i18n.t('rplace.external_pending'));
  } catch {
    // 非 Android 或尚无编辑会话时不打扰用户。
  }
}

onMounted(async () => {
  document.addEventListener('keydown', onKey);
  document.addEventListener('visibilitychange', onVisible);
  // 必须先查权限：list_places 的结果取决于授权状态，顺序颠倒会让
  // 首屏侧栏停在「未授权」的那份列表上，直到下一次刷新才对
  await loadStorageAccess();
  await loadPlaces();
  // 上次可能是在外部编辑途中被系统结束的，冲突与没传完的修改不能等到下次切前台才提
  void syncExternalEdits();
  await reloadRemotePlaces();
  // 远程「边扫边出」事件监听注册一次即可，不必阻塞首屏
  void ensureRemoteListeners();
  await refreshDeviceOverview();
  await refreshPasswordManagerStatus();

  // 拖放加密。移动端没有拖放，订阅了也收不到事件
  api.onFileDrop((ev) => {
    if (ev.type === 'enter' || ev.type === 'over') dropActive.value = true;
    else if (ev.type === 'leave') dropActive.value = false;
    else if (ev.type === 'drop') {
      dropActive.value = false;
      void onDropPaths(ev.paths || []);
    }
  }).then((un) => { unlistenDrop = un; });

  api.onFeishuPermission(payload => { if (payload.issue) permissionDialog.value = payload; })
    .then(un => { unlistenFeishuPermission = un; }).catch(() => {});
  // 后端锁定（任何入口）都要清掉界面上的解密内容
  api.onSessionLocked(() => { void onSessionLocked(); })
    .then((un) => { unlistenLocked = un; })
    .catch(() => { /* 没有事件通道时仍有 doLock 自己的清理 */ });

  // 自动锁定按配置启动。放在最后：它依赖配置读取，而前面几步
  // 都是界面首屏需要的，不该为它推迟。传入完整的锁定流程而不是只锁后端
  initAutoLock(doLock);
  await applySettings();
  // 起始目录放最后：它依赖 places 已加载（home 模式）且只在启动时跑一次，
  // 设置保存触发的 applySettings 不应把用户拽回起始目录
  await restoreStartupDir();
});

/** 读配置并应用到运行时。
 *
 * 设置页保存后也要调一次，否则改了超时要等到重启才生效——
 * 用户会以为设置没保存住。
 */
async function applySettings() {
  try {
    const c = await api.configGet();
    configureAutoLock(c.security);
    // 默认视图也在这里应用：它存在配置里，但界面启动时用的是
    // store 的初值，不读一次就永远是网格
    if (c.ui?.view === 'grid' || c.ui?.view === 'list') state.view = c.ui.view;
    // 缩略图开关：关闭后列表不再渲染缩略图 <img>，也就不发 /thumb 请求
    state.showThumbnails = c.ui?.thumbnails !== false;
  } catch {
    // 配置读不出来就用内置默认值：这不该阻止应用启动
  }
}
/** session://locked 的取消订阅函数。 */
let unlistenLocked: (() => void) | null = null;
let unlistenFeishuPermission: (() => void) | null = null;

/* ---------------- 拖放加密（桌面） ----------------
 *
 * 把文件从系统文件管理器拖进窗口：定位到它们所在的目录、选中它们，并弹出
 * 加密对话框。原来只能先在应用里找到那个目录再逐个选。 */
const dropActive = ref(false);
let unlistenDrop: (() => void) | null = null;

async function onDropPaths(paths: string[]) {
  if (!paths.length) return;
  const parents = await Promise.all(paths.map((p) => api.parentOf(p).catch(() => null)));
  const parent = parents[0];
  // 只处理同一目录里的一批：选择是按当前目录列表算的，跨目录选不到
  if (!parent || parents.some((p) => p !== parent)) {
    state.error = i18n.t('drop.mixed_dirs');
    return;
  }
  leaveOverlays();
  if (state.cwd !== parent || state.container) await navigate(parent);
  state.selected = paths.filter((p) => state.entries.some((e) => e.path === p));
  if (encryptable.value.length) openEncryptDialog();
  else setNotice(i18n.t('drop.nothing_to_encrypt'));
}

onBeforeUnmount(() => {
  unlistenFeishuPermission?.();
  unlistenLocked?.();
  unlistenDrop?.();
  document.removeEventListener('keydown', onKey);
  document.removeEventListener('visibilitychange', onVisible);
  unregisterAndroidBack();
});
</script>

<template>
  <RemoteScreen
    v-if="state.remoteMode"
    @open="onOpenRemote"
    @unlock="onRemoteUnlock"
  />

  <!-- 云盘（WebDAV 等远程位置）：位置列表 + 目录浏览 + 点播。
       与局域网对端 RemoteScreen 互斥，二者都不在时才是本地文件。 -->
  <TransferScreen
    v-else-if="state.transfersOpen"
    @pick="onPick"
    @devices="showDevices = true"
    @lang="switchLanguage"
    @new-remote="showNewRemote = true"
    @settings="showSettings = true"
    @lock="doLock"
    @quick-unlock="openQuickUnlock"
    @files="closeTransfers()"
    @places="closeTransfers()"
  />

  <PlaceBrowser
    v-else-if="state.placeBrowserOpen"
    @need-unlock="onRemotePlaceUnlock"
    @open="onOpenPlace"
    @close="onClosePlaceBrowser"
    @pick="onPick"
    @devices="showDevices = true"
    @lang="switchLanguage"
    @new-remote="showNewRemote = true"
    @settings="showSettings = true"
    @lock="doLock"
    @quick-unlock="openQuickUnlock"
  />

  <MainScreen
    v-else
    @new-folder="nameDlg = { mode: 'newfolder', initial: '', path: '' }"
    @delete-selected="onDeleteSelected"
    @selection-more="onSelectionMore"
    @open="onOpen"
    @menu="onEntryMenu"
    @encrypt="openEncryptDialog"
    @restore="showRestore = true"
    @manage-key="((keyError = ''), (keyTarget = $event))"
    @lock="doLock"
    @quick-unlock="openQuickUnlock"
    @pick="onPick"
    @lang="switchLanguage"
    @devices="showDevices = true"
    @settings="showSettings = true"
    @new-remote="showNewRemote = true"
    @places="onPlacesEntry"
  />

  <DevicePanel
    v-if="showDevices"
    @close="onDevicePanelClose"
    @connect="onConnectRemote"
  />

  <RestoreDialog
    v-if="showRestore"
    :targets="restorable"
    :current-dir="state.cwd"
    :busy="state.busy"
    @cancel="showRestore = false"
    @submit="onRestoreSubmit"
  />

  <EncryptDialog
    v-if="showEncrypt"
    :targets="encryptable"
    :busy="state.busy"
    :password-manager="passwordManagerStatus?.installed === true"
    :manager-credential="encryptCredential"
    @cancel="closeEncryptDialog"
    @submit="onEncryptSubmit"
    @password-manager="openPasswordManager('encrypt')"
    @clear-password-manager="encryptCredential = null"
  />

  <KeyDialog
    v-if="keyTarget"
    :entry="keyTarget"
    :is-tree="!!keyTarget.is_encrypted_dir"
    :error-files="keyErrorFiles"
    :retry-count="state.retry ? state.retry.paths.length : 0"
    :busy="state.busy"
    :error="keyError"
    :query-slots="onQuerySlots"
    @cancel="onKeyCancel"
    @retry="onKeyRetry"
    @submit="onKeySubmit"
    @remove-slot="onRemoveSlot"
  />

  <RecoveryDialog
    v-if="recoveryDlg && recoveryDlg.entry"
    :entry="recoveryDlg.entry"
    :mode="recoveryDlg.mode"
    :words="recoveryDlg.words"
    :may-have-evicted="recoveryDlg.mayHaveEvicted"
    :busy="state.busy"
    :error="recoveryError"
    @cancel="onRecoveryClose"
    @done="onRecoveryClose"
    @generate="onRecoveryGenerate"
    @restore="onRecoveryRestore"
  />
  <!-- Transition 只为离场：v-if 卸载时节点立刻消失，CSS 做不了退出动画 -->
  <Transition name="menu">
    <ContextMenu
      v-if="ctxMenu.entry"
      :items="ctxItems"
      :x="ctxMenu.x"
      :y="ctxMenu.y"
      :title="ctxTitle"
      @pick="onCtxPick"
      @close="closeContextMenu"
    />
  </Transition>

  <NameDialog
    v-if="nameDlg"
    :mode="nameDlg.mode"
    :initial="nameDlg.initial"
    :busy="state.busy"
    @cancel="nameDlg = null"
    @submit="onNameSubmit"
  />

  <UnlockDialog
    v-if="showUnlock"
    :busy="state.busy"
    :error="unlockError"
    :loaded="state.credentials"
    :device-key="deviceKeyReady"
    :password-manager="!unlockForRemote && passwordManagerStatus?.installed === true"
    @cancel="onUnlockCancel"
    @submit="onUnlockSubmit"
    @device-unlock="onDeviceUnlock"
    @password-manager="openPasswordManager('unlock')"
  />

  <PasswordManagerDialog
    v-if="showPasswordManager"
    :purpose="passwordManagerPurpose"
    :status="passwordManagerStatus"
    :entries="passwordManagerEntries"
    :busy="passwordManagerBusy || state.busy"
    :error="passwordManagerError"
    @cancel="closePasswordManager"
    @connect="connectPasswordManager"
    @forget="forgetPasswordManager"
    @refresh="retryPasswordManager"
    @select="selectPasswordManagerKey"
    @generate="generatePasswordManagerKey"
  />

  <PreviewOverlay
    v-if="previewFile"
    :key="previewFile.id"
    :file="previewFile"
    :has-prev="galleryHasPrev"
    :has-next="galleryHasNext"
    @close="previewEntry = null"
    @prev="galleryStep(-1)"
    @next="galleryStep(1)"
  />

  <PreviewOverlay
    v-if="remotePreview"
    :key="'r' + remotePreview.id"
    :file="remotePreview"
    remote
    @close="remotePreview = null"
  />

  <PreviewOverlay
    v-if="plainPreview"
    :key="'p' + plainPreview.id"
    :file="plainPreview"
    plain
    :has-prev="galleryHasPrev"
    :has-next="galleryHasNext"
    @prev="galleryStep(-1)"
    @next="galleryStep(1)"
    @close="plainPreview = null"
    @external="onPlainExternal"
  />

  <!-- 容器内文件：同一个预览组件，只是换 URL 前缀。
       不传 plain，所以兜底分支不会出现「用外部应用打开」——
       容器里的条目没有磁盘文件可交给系统程序 -->
  <PreviewOverlay
    v-if="citemPreview"
    :key="'c' + citemPreview.id"
    :file="citemPreview"
    in-container
    :has-prev="galleryHasPrev"
    :has-next="galleryHasNext"
    @prev="galleryStep(-1)"
    @next="galleryStep(1)"
    @close="citemPreview = null"
  />

  <!-- 云盘文件：同一个预览组件，URL 前缀换成 /pfile/。
       关闭时要释放后端来源句柄，所以走专门的 close 处理。 -->
  <PreviewOverlay
    v-if="placePreview"
    :key="'f' + placePreview.id"
    :file="placePreview"
    place
    @close="onClosePlacePreview"
    @external-readonly="onPlaceExternal(false)"
    @external-edit="onPlaceExternal(true)"
  />

  <!-- 设置。语言改动要立刻生效，所以它自己 emit 一个 lang 事件，
       而不是等关闭后统一应用——用户选完语言却看不到变化，
       无法确认自己选对了 -->
  <SettingsDialog
    v-if="showSettings"
    @close="onSettingsClose"
    @lang="onSettingsLang"
    @lock="onSettingsLock"
    @devices="onSettingsDevices"
    @places="onSettingsPlaces"
  />

  <NewRemoteDialog
    v-if="showNewRemote"
    @cancel="showNewRemote = false"
    @pick="onNewRemotePick"
    @reattached="onTelegramReattached"
  />

  <RemotePlaceDialog
    v-if="showAddPlace"
    @cancel="showAddPlace = false"
    @added="onPlaceAdded"
  />
  <RemotePlaceDialog
    v-if="state.editPlaceFor"
    :place-id="state.editPlaceFor"
    @cancel="state.editPlaceFor = null"
    @edited="onPlaceEdited"
  />

  <FeishuLoginDialog v-if="showFeishuLogin" :place-id="reauthorizeFeishu" @cancel="showFeishuLogin = false" @done="onFeishuDone" />
  <FeishuPermissionDialog v-if="permissionDialog" v-bind="permissionDialog" @close="permissionDialog = null" @reauthorize="onFeishuReauthorize" />

  <TelegramLoginDialog
    v-if="showTelegramLogin"
    @cancel="showTelegramLogin = false"
    @done="onTelegramDone"
  />

  <TgEncryptDialog
    v-if="state.tgEncryptFor"
    :name="state.tgEncryptFor.name"
    :busy="state.tgEncryptBusy"
    @cancel="cancelTgEncrypt"
    @submit="confirmTgEncrypt"
  />

  <TgUnlockDialog
    v-if="state.tgUnlockFor"
    :name="state.tgUnlockFor.name"
    :busy="state.tgUnlockBusy"
    :error="state.tgUnlockError"
    @cancel="cancelTgUnlock"
    @submit="confirmTgUnlock"
  />

  <VirtualPickerDialog v-if="state.addToVirtual" />
  <UploadTargetDialog v-if="state.uploadTo" />
  <TelegramForwardDialog v-if="state.telegramForward" />
  <TelegramCacheAllDialog v-if="state.telegramCacheAll" />
  <TelegramAdvancedSearchDialog v-if="state.telegramAdvancedSearch" />

  <!-- 虚拟位置加密：复用 Telegram 的加密对话框组件（同款密码 + KDF 档）。 -->
  <TgEncryptDialog
    v-if="state.vEncryptFor"
    :name="state.vEncryptFor.name"
    :busy="state.vEncryptBusy"
    @cancel="cancelVirtualEncrypt"
    @submit="confirmVirtualEncrypt"
  />

  <!-- 虚拟位置解锁：复用 Telegram 解锁对话框，错误文案来自 vUnlockError。 -->
  <TgUnlockDialog
    v-if="state.vUnlockFor"
    :name="state.vUnlockFor.name"
    :busy="state.vUnlockBusy"
    :error="state.vUnlockError"
    @cancel="cancelVirtualUnlock"
    @submit="confirmVirtualUnlock"
  />

  <!-- 拖放提示：文件拖到窗口上方时出现 -->
  <Transition name="fade">
    <div v-if="dropActive" class="drop-hint" aria-hidden="true">
      <div class="drop-card"><AppIcon name="lock" :size="28" />{{ i18n.t('drop.hint') }}</div>
    </div>
  </Transition>

  <!-- 应用内确认 / 输入 / 密码框（替代 window.confirm / prompt），放最后保证在最上层 -->
  <ExternalConflictDialog
    v-if="externalConflicts.length"
    :items="externalConflicts"
    @close="postponeExternalConflicts"
    @resolved="onExternalResolved"
  />
  <AskDialog />
</template>
