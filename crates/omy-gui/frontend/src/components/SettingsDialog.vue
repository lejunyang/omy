<script setup lang="ts">
/** 设置：PC 是左列分类的弹窗，移动端是列表 + 二级页。
 *
 * # 为什么需要这个组件
 *
 * 语言与主题原先是顶栏的两个图标，移动端底栏也各占一格。底栏要腾出
 * 位置给「远程」，这两格没了地方；而远程位置又带来缓存、扫描并发等
 * 一批配置。散在各处迟早找不到，收进一个入口是必然的。
 *
 * # 桌面与移动共用这一个组件
 *
 * 不复制出一个 MobileSettings：分类、表单项、保存逻辑完全一样，
 * 分成两份迟早出现「桌面改了移动端还是老样子」。差异只在外壳——
 * 桌面是两栏弹窗，移动端是单栏列表加二级页。
 *
 * # 改动即时生效，但落盘是整份写回
 *
 * 语言和主题改完要立刻能看到效果（否则用户不知道选对没有），
 * 所以这两项在 change 时就应用；其余项在关闭时统一保存。
 */

import { ref, computed, onMounted, onBeforeUnmount } from 'vue';
import * as i18n from '../i18n';
import { isMobile } from '../viewport';
import { isAndroid, registerMobileBack } from '../mobile-platform';
import { setAccent, setTheme } from '../theme';
import AccentPicker from './AccentPicker.vue';
import FileKeysDialog from './FileKeysDialog.vue';
import { fileKeys, refreshFileKeys } from '../file-keys';
import * as api from '../api';
import { state, setNotice, reloadRemotePlaces } from '../store';

const emit = defineEmits(['close', 'lang', 'lock', 'devices', 'places']);

/** 当前分类。`cache` 是「远程位置」的二级页。 */
const pane = ref('general');
/** 移动端：null 表示停在主列表，否则是当前二级页的分类名。 */
const mobilePane = ref(null);
/** 移动端返回栈：记录进入当前二级页之前的层级，返回时逐级弹出。
 *  原来 backMobile 硬编码「cache 的上级是 remote」，但 cache 其实是从
 *  pinned 页进的——于是从缓存返回会跳到「远程位置」而不是回上一级
 *  （用户报的返回栈错乱）。用栈就不必猜每个页的父级。 */
const mobileStack = ref([]);

/** 整份配置。读失败时用空对象兜底，界面显示默认值而不是白屏。 */
const cfg = ref(null);
const paths = ref({ config: '', cache: '', data: '', log: '', portable: false });
const loading = ref(true);
const error = ref('');

/** 远程密文缓存的真实用量，来自后端（{used,limit,root}）。
 *  配置里的 cache_limit 是「将要保存」的值，这里是「磁盘上现在」的值。 */
const cacheUsage = ref({ used: 0, limit: 0, root: '', pinned_used: 0, pinned_files: 0 });
const clearing = ref(false);
/** 自动模式下当前从操作系统探测到的实际代理；空表示系统代理未启用。 */
const telegramSystemProxy = ref('');
const telegramProxyChecking = ref(false);
const telegramProxyCheck = ref<any>(null);

async function checkTelegramProxy() {
  if (!cfg.value || telegramProxyChecking.value) return;
  telegramProxyChecking.value = true;
  telegramProxyCheck.value = null;
  error.value = '';
  try {
    // 检查的必须是将要生效的全局策略，先保存再调用统一的后端自检；
    // 不额外传一份前端临时代理，否则登录与业务连接又会出现第二套来源。
    await api.configSet(cfg.value);
    telegramProxyCheck.value = await api.telegramCheckConnection();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.telegram_proxy_check_failed'));
  } finally {
    telegramProxyChecking.value = false;
  }
}

/** 当前会话已装入的密码数量，安全页显示 + 判断「立即锁定」是否可点。 */
const loadedCount = ref(0);

/** KeePassXC 便携版路径：空输入必须回写 null 才能恢复自动探测。
 * 直接把空字符串写进 Option<String> 会变成“显式指定了空路径”，后端按安全
 * 规则拒绝回退，标准安装也会因此被误报成未找到。 */
const keepassxcProxyPath = computed({
  get: () => cfg.value?.password_managers?.keepassxc?.proxy_path ?? '',
  set: (value: string) => {
    if (cfg.value?.password_managers?.keepassxc) {
      cfg.value.password_managers.keepassxc.proxy_path = value.trim() || null;
    }
  },
});

/** 关于页的版本信息，来自后端编译期常量。 */
const aboutInfo = ref<any>({});

/** 已连接的远程位置数量，设置主页「已连接的位置」摘要用。
 *  单独拉一次，不依赖此刻是否正开着云盘浏览器（那里才会 reload 列表）。 */
const remotePlaceCount = ref(0);

/** Android 原生层保存的文件格式默认应用。桌面端不维护第二套关联表。 */
const fileAssociations = ref<any[]>([]);
const associationLoading = ref(false);
const associationRemoving = ref('');

async function loadFileAssociations() {
  if (!isAndroid) return;
  associationLoading.value = true;
  try {
    const result = await api.listFileAssociations();
    fileAssociations.value = result?.supported && Array.isArray(result.items) ? result.items : [];
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.file_associations_load_failed'));
  } finally {
    associationLoading.value = false;
  }
}

async function removeFileAssociation(item: any) {
  if (associationRemoving.value) return;
  associationRemoving.value = item.extension || '_no_extension';
  try {
    await api.clearFileAssociation(item.extension || '');
    fileAssociations.value = fileAssociations.value.filter((x) => x.extension !== item.extension);
    setNotice(i18n.t('settings.file_association_removed'));
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.file_association_remove_failed'));
  } finally {
    associationRemoving.value = '';
  }
}

/** 跳到完整的设备与共享面板：配对/撤销需要先解锁设备库，
 *  不在设置弹窗里复制那套流程与计数（库没解锁时计数会失真成 0）。
 *  跳走前先保存，否则在这一页改的本机名称/自启会丢。 */
async function openDevices() {
  await save();
  emit('devices');
}

async function loadCacheUsage() {
  try {
    cacheUsage.value = await api.remoteCacheUsage();
  } catch {
    // 用量读不出来不应挡住设置页：保留 0，清理按钮会因 used=0 禁用
  }
}

/** 分类定义。顺序按使用频率，不按模块划分——「通用」放第一是因为
 *  语言和主题是最常被找的两项。 */
const PANES = [
  { key: 'general', icon: '⚙️', label: 'settings.general' },
  { key: 'remote', icon: '☁️', label: 'settings.remote' },
  { key: 'security', icon: '🔐', label: 'settings.security' },
  { key: 'encrypt', icon: '🔒', label: 'settings.encrypt_defaults' },
  { key: 'playback', icon: '🎬', label: 'settings.playback' },
  { key: 'devices', icon: '📡', label: 'settings.devices' },
  { key: 'about', icon: 'ℹ️', label: 'settings.about' },
];

/**
 * 移动端主列表不渲染通用分类按钮：「通用」整组直接平铺到设置主页
 * （语言/主题原本在底栏一点即切，收进设置后还要点两层才够到就是退步）。
 * 其余分类在模板里按「远程位置 / 安全 / 其他」分组、并带当前值摘要，
 * 顺序与分组见模板；PC 端左栏仍用完整的 PANES（含通用页）。
 */

/** 缓存上限的可选值（字节）。0 表示不限制。 */
const CACHE_LIMITS = [
  { v: 512 * 1024 * 1024, k: '512 MB' },
  { v: 1024 * 1024 * 1024, k: '1 GB' },
  { v: 2 * 1024 * 1024 * 1024, k: '2 GB' },
  { v: 5 * 1024 * 1024 * 1024, k: '5 GB' },
  { v: 10 * 1024 * 1024 * 1024, k: '10 GB' },
  { v: 0, k: 'settings.cache_unlimited' },
];

/** 自动锁定的可选值（秒）。0 表示从不。 */
const LOCK_OPTIONS = [0, 300, 600, 1800, 3600];

/** 公私钥管理单独成对话框：设置页只放一行摘要，保持与其它设置行一致的布局 */
const showFileKeys = ref(false);
const fileKeySummary = computed(() => {
  const pairs = fileKeys.value.filter((k) => k.has_private_key).length;
  return i18n.t('file_keys.summary', { pairs, publics: fileKeys.value.length - pairs });
});

onMounted(async () => {
  try {
    const [c, p] = await Promise.all([api.configGet(), api.configPaths()]);
    cfg.value = c;
    paths.value = p;
    await dkRefresh();
    // 摘要读不出来不影响其它设置；打开管理对话框时会再读一次并显示错误
    void refreshFileKeys().catch(() => {});
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.load_failed'));
  } finally {
    loading.value = false;
  }
  // 系统代理探测只是自动模式的辅助展示；失败时显示“直连”，不能拖垮整张设置页。
  try {
    telegramSystemProxy.value = await api.telegramSystemProxy();
  } catch {
    telegramSystemProxy.value = '';
  }
  // 用量与配置独立加载：配置失败不该连累用量显示
  loadCacheUsage();
  // Android 格式关联由原生层维护；桌面端不显示这一组。
  loadFileAssociations();
  // 读不出来按 0 处理：按钮会因此禁用，不会误导用户去锁一个空会话
  try {
    loadedCount.value = Number(await api.credentialCount()) || 0;
  } catch {
    loadedCount.value = 0;
  }
  // 版本信息读不出来就保留占位默认值，不挡住整个设置页
  try {
    aboutInfo.value = await api.appAbout();
  } catch {
    /* 用内置占位 */
  }
  // 位置数读不出来按 0 显示，不挡住设置页
  try {
    const places = await api.remotePlaceList();
    remotePlaceCount.value = Array.isArray(places) ? places.length : 0;
  } catch {
    remotePlaceCount.value = 0;
  }
});

/** 保存整份配置。
 *
 * 失败必须让用户知道：静默失败会让他以为改好了，下次启动才发现没生效，
 * 那时已经无从判断是哪一步出的问题。
 */
async function save() {
  // 配置没读出来就没有可保存的内容：放行，否则设置页关不掉、底栏也走不了
  if (!cfg.value) return true;
  try {
    await api.configSet(cfg.value);
    // 缓存上限/目录改了要让运行中的后端立刻换缓存实例，否则要等重启；
    // 失败不阻断关闭——配置已落盘，重启后仍会生效
    try {
      await api.remoteCacheApply(
        cfg.value.remote?.cache_limit,
        cfg.value.remote?.cache_dir ?? null,
      );
      await loadCacheUsage();
    } catch {
      /* 重建失败不影响配置已保存 */
    }
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.save_failed'));
    return false;
  }
  return true;
}

async function onClose() {
  const ok = await save();
  if (ok) emit('close');
}

/** 安全页「立即锁定」：先把设置落盘，再交给 App 走统一的锁定收尾
 *  （关各类预览、清会话），避免在这里只调 lock 而留下打开的解密预览。 */
async function lockNow() {
  await save();
  emit('lock');
}

/** 语言要立刻生效：选完还得关掉设置页才看到变化的话，
 *  用户无法确认自己选对了。 */
function onLanguage(v) {
  cfg.value.ui.language = v;
  emit('lang', v);
}

/** 主题同理，立即应用。 */
function onTheme(v) {
  cfg.value.ui.theme = v;
  setTheme(v);
}

/** 主题色同样立即应用：色块点下去界面就该变，否则用户无从比较。 */
function onAccent(v) {
  cfg.value.ui.accent = v;
  setAccent(v);
}

/** 「通用」组的几项设置。桌面在右侧面板、移动端在主列表里平铺，
 *  两处原来各写一份模板，顺序已经不一致了；加选项时只改一边也不会有
 *  任何检查报错。现在两处都从这里渲染。 */
interface GeneralField {
  /** 也是 data-sf 的取值（移动端加 m_ 前缀，探针按它定位） */
  key: 'language' | 'theme' | 'accent' | 'view' | 'startup';
  label: string;
  /** 主题色用色块而不是下拉框，没有 options */
  options: { value: string; label: string }[];
}
const generalFields = computed<GeneralField[]>(() => [
  {
    key: 'language',
    label: 'settings.language',
    options: [
      { value: 'auto', label: i18n.t('settings.follow_system') },
      // 语言名不翻译：切到看不懂的语言后，用户得能认出自己的那一项
      { value: 'zh-CN', label: '简体中文' },
      { value: 'en', label: 'English' },
    ],
  },
  {
    key: 'theme',
    label: 'settings.theme',
    options: [
      { value: 'auto', label: i18n.t('settings.follow_system') },
      { value: 'dark', label: i18n.t('settings.theme_dark') },
      { value: 'light', label: i18n.t('settings.theme_light') },
    ],
  },
  { key: 'accent', label: 'settings.accent', options: [] },
  {
    key: 'view',
    label: 'settings.default_view',
    options: [
      { value: 'grid', label: i18n.t('view.grid') },
      { value: 'list', label: i18n.t('view.list') },
    ],
  },
  {
    key: 'startup',
    label: 'settings.startup',
    options: [
      { value: 'last', label: i18n.t('settings.startup_last') },
      { value: 'home', label: i18n.t('settings.startup_home') },
    ],
  },
]);

/** 语言、主题、主题色要立即生效，其余只写回配置，随「保存」落盘。 */
function setGeneral(key: GeneralField['key'], v: string) {
  if (key === 'language') onLanguage(v);
  else if (key === 'theme') onTheme(v);
  else if (key === 'accent') onAccent(v);
  else cfg.value.ui[key] = v;
}

function lockLabel(secs) {
  if (secs === 0) return i18n.t('settings.lock_never');
  if (secs < 3600) return i18n.t('settings.lock_minutes', { n: Math.round(secs / 60) });
  return i18n.t('settings.lock_hours', { n: Math.round(secs / 3600) });
}

/** 立即清空远程密文缓存，返回后刷新用量。清的只是密文块，不碰云端文件。 */
async function clearCache() {
  if (clearing.value) return;
  clearing.value = true;
  try {
    // 后端 clear 直接返回清空后的已用字节数（u6），不是对象
    const used = await api.remoteCacheClear();
    cacheUsage.value = { ...cacheUsage.value, used: Number(used) || 0 };
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.cache_clear_failed'));
  } finally {
    clearing.value = false;
  }
}

/** 永久保留清单。进入该页时拉一次，取消后就地去掉那一行。 */
const pinned = ref([]);
const pinnedLoading = ref(false);
const unpinning = ref('');

/** 永久清单里一行的稳定标识。相对目录由后端生成并经过路径校验。 */
function pinnedRowId(f) {
  return f.relative_dir;
}

async function openPinnedPane() {
  if (isMobile.value) {
    mobileStack.value.push(mobilePane.value);
    mobilePane.value = 'pinned';
  } else {
    pane.value = 'pinned';
  }
  pinnedLoading.value = true;
  try {
    // 先刷新位置列表，再读取永久文件清单。清单本身使用稳定远程来源，
    // 即使原位置已经被移除也仍可理解、可删除。
    await reloadRemotePlaces();
    pinned.value = await api.remoteCacheListPinned();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.pinned_list_failed'));
  } finally {
    pinnedLoading.value = false;
  }
}

/** 取消一个文件的永久保留。释放的字节数由后端返回，用来更新那两个数字。 */
async function unpinOne(f) {
  const rid = pinnedRowId(f);
  if (unpinning.value) return;
  unpinning.value = rid;
  try {
    const freed = await api.remoteCacheUnpinByKey(f.relative_dir);
    pinned.value = pinned.value.filter((x) => pinnedRowId(x) !== rid);
    // 永久层的用量与文件数要跟着变，否则用户清完回上一页
    // 还看到原来那个数字，会以为没清掉
    const u = cacheUsage.value;
    cacheUsage.value = {
      ...u,
      pinned_used: Math.max(0, (u.pinned_used || 0) - (Number(freed) || 0)),
      pinned_files: Math.max(0, (u.pinned_files || 0) - 1),
    };
    setNotice(i18n.t('settings.pinned_unpinned',
      { size: i18n.formatSize(Number(freed) || 0) }));
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.pinned_unpin_failed'));
  } finally {
    unpinning.value = '';
  }
}

/** 实际生效的缓存目录：后端返回的 root 比配置推断更准（自定义可能建不起来）。 */
const cacheRoot = computed(() => cacheUsage.value.root || paths.value.cache || '');

/** 用量百分比；不限上限时不画填充比例（没有 100% 可言）。 */
const usedPct = computed(() => {
  const { used, limit } = cacheUsage.value;
  if (!limit || limit <= 0) return 0;
  return Math.min(100, Math.round((used / limit) * 100));
});

const usedText = computed(() => {
  const { used, limit } = cacheUsage.value;
  if (limit && limit > 0) {
    return `${i18n.formatSize(used)} / ${i18n.formatSize(limit)}`;
  }
  return `${i18n.formatSize(used)} · ${i18n.t('settings.cache_unlimited')}`;
});

/** 永久缓存的显示文本：**绝对值 + 文件计数，没有分母**。
 *
 * 14 号文档 §8.4.1 明确不要给它画进度条——一旦画了条，用户就会去找
 * 「那上限是多少」，而答案是没有上限。
 */
const pinnedText = computed(() => {
  const { pinned_used: used, pinned_files: files } = cacheUsage.value;
  return `${i18n.formatSize(used || 0)}（${i18n.tn('settings.pinned_files', files || 0)}）`;
});

/** 移动端进入二级页：把当前层级压栈，便于逐级返回。 */
function goMobile(key) {
  mobileStack.value.push(mobilePane.value);
  mobilePane.value = key;
}

/** 进入「密文缓存」二级页（PC 与移动共用同一 pane）。 */
function openCachePane() {
  // isMobile 是 readonly(ref)，在 <script lang="ts"> 里必须取 .value，
  // 直接判断 ref 对象永远为真——那会让桌面端也走移动分支、PC 缓存页进不去
  if (isMobile.value) {
    mobileStack.value.push(mobilePane.value);
    mobilePane.value = 'cache';
  } else {
    pane.value = 'cache';
  }
  // 进页面前刷一次用量，避免看到上次的旧数字
  loadCacheUsage();
}

/** 移动端标题栏返回：弹出返回栈，回到进入当前页之前的那一层。
 *  栈空则回主列表（null）。不再硬编码某页的父级。 */
function backMobile() {
  mobilePane.value = mobileStack.value.length ? mobileStack.value.pop() : null;
}

/** 供 Android 全局返回使用：二级页只退一层，主页交给 App 关闭设置。 */
function handleMobileBack() {
  if (!isMobile.value || !mobilePane.value) return false;
  backMobile();
  return true;
}

defineExpose({ handleMobileBack });

const unregisterBack = registerMobileBack(() => {
  if (handleMobileBack()) return true;
  void onClose();
  return true;
});

onBeforeUnmount(unregisterBack);

/** 移动端底栏切到别的 tab：先把设置的移动端二级页/返回栈**清干净**，再离开。
 *
 * 不清的话，下次再进设置会停在上次那个二级页，而且更要命的是——设置是个盖住
 * 整屏的模态，切走时若不显式 emit('close') 让上层关掉 showSettings，模态会一直
 * 压在文件/远程页上面，表现成「点了别的 tab 进不去」（本 bug 的根因：二级页
 * 返回后底栏点击没有一条能真正关掉设置层的路径）。
 *
 * 离开前必须先保存：底栏是手机上离开设置的主要出口（移动端没有关闭按钮），
 * 不保存的话在这里改的自动锁定、加密默认值、默认视图全部丢失，语言和主题
 * 当下看着生效了、重启又变回去。保存失败就留在设置页，让用户看到错误。 */
async function leaveTo(tab) {
  if (!(await save())) return;
  mobilePane.value = null;
  mobileStack.value = [];
  if (tab === 'files') emit('close');
  else if (tab === 'places') emit('places');
  else if (tab === 'devices') emit('devices');
}

/** 移动端二级页标题（cache 不在 PANES 里，单独给名）。 */
const paneTitle = computed(() => {
  // 同上，isMobile 在 JS 中要取 .value
  const key = isMobile.value ? mobilePane.value : pane.value;
  if (key === 'cache') return i18n.t('settings.cache_title');
  return i18n.t(PANES.find((p) => p.key === key)?.label || 'settings.title');
});

// ── 免密解锁（Windows Hello + TPM）─────────────────────────────

/** 这台电脑支持吗、当前位置启用了吗。 */
const dk = ref({ available: false, enrolled: false });
const dkPassword = ref('');
const dkBusy = ref(false);
const dkNotice = ref('');

async function dkRefresh() {
  try {
    dk.value = await api.deviceKeyStatus(state.cwd);
  } catch {
    // 查不到就当不可用，整行不显示。这里不弹错：用户是来看设置的，
    // 「免密解锁状态查询失败」对他没有意义
    dk.value = { available: false, enrolled: false };
  }
}

async function dkEnroll() {
  dkBusy.value = true;
  dkNotice.value = '';
  error.value = '';
  try {
    const r = await api.deviceKeyEnroll(state.cwd, dkPassword.value);
    // 成功后立刻清掉密码：它没有必要在内存里多留一秒
    dkPassword.value = '';
    // 没覆盖到的文件要说出来：用户以为全都能免密了，忘了密码就真的打不开它们
    dkNotice.value = [
      i18n.t('devicekey.enroll_done'),
      r.failed.length ? i18n.t('devicekey.enroll_failed', { files: r.failed.join('、') }) : '',
      r.skipped ? i18n.t('devicekey.enroll_skipped', { n: r.skipped }) : '',
      r.recovery_at_risk ? i18n.t('keymgmt.recovery_at_risk') : '',
    ].filter(Boolean).join(' ');
    await dkRefresh();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.te('device_key_enroll_failed'));
  } finally {
    dkBusy.value = false;
  }
}

async function dkForget() {
  dkBusy.value = true;
  dkNotice.value = '';
  error.value = '';
  try {
    await api.deviceKeyForget(state.cwd);
    dkNotice.value = i18n.t('devicekey.forget_done');
    await dkRefresh();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.te('device_key_forget_failed'));
  } finally {
    dkBusy.value = false;
  }
}

/** 缓存入口摘要：已用 / 上限 · LRU 淘汰。 */
const cacheSummary = computed(() => `${usedText.value} · ${i18n.t('settings.cache_lru')}`);

/** 在系统文件管理器里打开缓存目录（仅桌面端有此按钮）。 */
async function openCacheDir() {
  try {
    await api.remoteCacheOpenDir();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('settings.cache_open_failed'));
  }
}

/** 在系统文件管理器里打开日志目录（仅桌面端）。 */
async function openLogDir() {
  try {
    await api.openLogDir();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.te('log_open_failed'));
  }
}
</script>

<template>
  <div class="mask" @click.self="onClose">
    <div class="setdlg" :class="{ mob: isMobile }">
      <!-- 标题栏：移动端在二级页时显示返回箭头 -->
      <div class="seth">
        <button
          v-if="isMobile && mobilePane"
          class="iconbtn"
          data-si="back"
          :aria-label="i18n.t('common.back')"
          @click="backMobile"
        >
          <AppIcon name="arrowLeft" />
        </button>
        <span class="sethn">{{ paneTitle }}</span>
        <button
          v-if="!isMobile"
          class="iconbtn close"
          data-si="close"
          :aria-label="i18n.t('common.close')"
          @click="onClose"
        >
          <AppIcon name="close" />
        </button>
      </div>

      <div v-if="loading" class="pane">{{ i18n.t('busy.loading') }}</div>
      <div v-else-if="!cfg" class="pane err">{{ error }}</div>

      <div v-else class="setbody" :class="{ mob: isMobile }">
        <!-- 桌面：左列分类 -->
        <nav v-if="!isMobile" class="setnav">
          <button
            v-for="p in PANES"
            :key="p.key"
            class="snav"
            :class="{ on: pane === p.key || (pane === 'cache' && p.key === 'remote') }"
            :data-sp="p.key"
            @click="pane = p.key"
          >
            <AppIcon :name="p.icon" />
            <span>{{ i18n.t(p.label) }}</span>
          </button>
        </nav>

        <!-- 移动端主列表：通用高频项直接平铺可改，其余为二级页入口 -->
        <div v-if="isMobile && !mobilePane" class="mlist">
          <!-- 语言/主题原本在底栏一点即切，收进设置后必须在主页一层就够得到 -->
          <div class="mgh">{{ i18n.t('settings.general') }}</div>
          <div v-for="f in generalFields" :key="f.key" class="mqrow">
            <label :id="`m-lb-${f.key}`" class="mqlb" :for="`m-set-${f.key}`">{{ i18n.t(f.label) }}</label>
            <AccentPicker
              v-if="f.key === 'accent'"
              :model-value="cfg.ui.accent"
              :labelledby="`m-lb-${f.key}`"
              @update:model-value="setGeneral('accent', $event)"
            />
            <select
              v-else
              :id="`m-set-${f.key}`"
              :data-sf="`m_${f.key}`"
              :value="cfg.ui[f.key]"
              @change="setGeneral(f.key, ($event.target as HTMLSelectElement).value)"
            >
              <option v-for="o in f.options" :key="o.value" :value="o.value">{{ o.label }}</option>
            </select>
          </div>

          <div class="mgh">{{ i18n.t('settings.remote') }}</div>
          <button class="mrow" type="button" data-sp="telegram_proxy_mobile" @click="goMobile('remote')">
            <span class="mri" aria-hidden="true"><AppIcon name="send" /></span>
            <span class="mrt">{{ i18n.t('settings.telegram_proxy') }}</span>
            <span class="mrv">{{ cfg.remote.telegram_proxy_mode === 'manual'
              ? i18n.t('settings.telegram_proxy_manual')
              : i18n.t('settings.telegram_proxy_system') }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>
          <button class="mrow" type="button" data-sp="remote" @click="goMobile('remote')">
            <span class="mri" aria-hidden="true"><AppIcon name="cloud" /></span>
            <span class="mrt">{{ i18n.t('settings.connected_places') }}</span>
            <span class="mrv">{{ remotePlaceCount }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>
          <button class="mrow" type="button" data-sf="cache_entry" @click="openCachePane">
            <span class="mri" aria-hidden="true"><AppIcon name="database" /></span>
            <span class="mrt">{{ i18n.t('settings.cache_title') }}</span>
            <span class="mrv">{{ usedText }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>

          <div class="mgh">{{ i18n.t('settings.group_security') }}</div>
          <button class="mrow" type="button" data-sp="security" @click="goMobile('security')">
            <span class="mri" aria-hidden="true"><AppIcon name="folder-lock" /></span>
            <span class="mrt">{{ i18n.t('settings.security') }}</span>
            <span class="mrv" v-if="cfg">{{ lockLabel(cfg.security.auto_lock_secs) }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>
          <button class="mrow" type="button" data-sp="encrypt" @click="goMobile('encrypt')">
            <span class="mri" aria-hidden="true"><AppIcon name="lock" /></span>
            <span class="mrt">{{ i18n.t('settings.encrypt_defaults') }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>
          <button class="mrow" type="button" data-sp="devices" @click="goMobile('devices')">
            <span class="mri" aria-hidden="true"><AppIcon name="radio" /></span>
            <span class="mrt">{{ i18n.t('settings.devices') }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>

          <div class="mgh">{{ i18n.t('settings.group_other') }}</div>
          <button class="mrow" type="button" data-sp="playback" @click="goMobile('playback')">
            <span class="mri" aria-hidden="true"><AppIcon name="video" /></span>
            <span class="mrt">{{ i18n.t('settings.playback') }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>
          <button class="mrow" type="button" data-sp="about" @click="goMobile('about')">
            <span class="mri" aria-hidden="true"><AppIcon name="help" /></span>
            <span class="mrt">{{ i18n.t('settings.about') }}</span>
            <span class="mrv">{{ aboutInfo.app_version }}</span>
            <span class="mra" aria-hidden="true">›</span>
          </button>
          <!-- 主列表也要能看到保存失败：底栏/返回键离开时就是在这一层保存的 -->
          <div v-if="error" class="err" data-sf="m_error">{{ error }}</div>
        </div>

        <!-- 内容区 -->
        <section
          v-if="!isMobile || mobilePane"
          class="pane"
          :data-pane="isMobile ? mobilePane : pane"
        >
          <!-- 通用 -->
          <template v-if="(isMobile ? mobilePane : pane) === 'general'">
            <div v-for="f in generalFields" :key="f.key" class="row">
              <label :id="`lb-${f.key}`" class="lb" :for="`set-${f.key}`">{{ i18n.t(f.label) }}</label>
              <AccentPicker
                v-if="f.key === 'accent'"
                :model-value="cfg.ui.accent"
                :labelledby="`lb-${f.key}`"
                @update:model-value="setGeneral('accent', $event)"
              />
              <select
                v-else
                :id="`set-${f.key}`"
                :data-sf="f.key"
                :value="cfg.ui[f.key]"
                @change="setGeneral(f.key, ($event.target as HTMLSelectElement).value)"
              >
                <option v-for="o in f.options" :key="o.value" :value="o.value">{{ o.label }}</option>
              </select>
            </div>
          </template>

          <!-- 远程位置 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'remote'">
            <div class="row proxy-row">
              <label class="lb">{{ i18n.t('settings.telegram_proxy') }}</label>
              <div class="fld proxy-settings">
                <select data-sf="telegram_proxy_mode" v-model="cfg.remote.telegram_proxy_mode" @change="telegramProxyCheck = null">
                  <option value="system">{{ i18n.t('settings.telegram_proxy_system') }}</option>
                  <option value="manual">{{ i18n.t('settings.telegram_proxy_manual') }}</option>
                </select>
                <input
                  v-if="cfg.remote.telegram_proxy_mode === 'manual'"
                  v-model="cfg.remote.telegram_proxy"
                  data-sf="telegram_proxy"
                  type="text"
                  placeholder="socks5://127.0.0.1:7897"
                  spellcheck="false"
                  @input="telegramProxyCheck = null"
                  @keydown.enter.prevent="checkTelegramProxy"
                />
                <div v-else class="proxy-current" data-sf="telegram_system_proxy">
                  {{ telegramSystemProxy || i18n.t('settings.telegram_proxy_none') }}
                </div>
                <div class="proxy-actions">
                  <button
                    class="btn small"
                    type="button"
                    data-sf="telegram_proxy_check"
                    :disabled="telegramProxyChecking || (cfg.remote.telegram_proxy_mode === 'manual' && !cfg.remote.telegram_proxy.trim())"
                    @click="checkTelegramProxy"
                  >
                    {{ telegramProxyChecking ? i18n.t('settings.telegram_proxy_checking') : i18n.t('settings.telegram_proxy_check') }}
                  </button>
                  <span
                    v-if="telegramProxyCheck"
                    class="proxy-check-result"
                    :class="{ ok: telegramProxyCheck.status === 'ok', bad: telegramProxyCheck.status !== 'ok' }"
                    data-sf="telegram_proxy_result"
                  >
                    {{ i18n.t(`settings.telegram_proxy_result_${telegramProxyCheck.status}`) }}
                  </span>
                </div>
                <div class="desc">{{ i18n.t('settings.telegram_proxy_desc') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.scan_scope') }}</label>
              <div class="fld">
                <select data-sf="scan_omy_only" v-model="cfg.remote.scan_omy_only">
                  <option :value="true">{{ i18n.t('settings.scan_omy_only') }}</option>
                  <option :value="false">{{ i18n.t('settings.scan_all_files') }}</option>
                </select>
                <div class="desc">{{ i18n.t('settings.scan_scope_desc') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.concurrency') }}</label>
              <div class="fld">
                <select data-sf="scan_concurrency" v-model.number="cfg.remote.scan_concurrency">
                  <option :value="4">4</option>
                  <option :value="8">8</option>
                  <option :value="16">16</option>
                </select>
                <div class="desc">{{ i18n.t('settings.concurrency_desc') }}</div>
              </div>
            </div>

            <div class="row">
              <label class="lb">{{ i18n.t('settings.transfer_concurrency') }}</label>
              <div class="fld">
                <select data-sf="transfer_concurrency" v-model.number="cfg.remote.transfer_concurrency">
                  <option v-for="n in [1, 2, 3, 4, 6, 8]" :key="n" :value="n">{{ n }}</option>
                </select>
                <div class="desc">{{ i18n.t('settings.transfer_concurrency_desc') }}</div>
              </div>
            </div>

            <!-- 缓存内容较多，独立成二级页；这里只给一行摘要（对齐原型） -->
            <button class="subentry" type="button" data-sf="cache_entry" @click="openCachePane">
              <span class="se-ico" aria-hidden="true"><AppIcon name="database" /></span>
              <span class="se-body">
                <span class="se-title">{{ i18n.t('settings.cache_title') }}</span>
                <span class="se-desc">{{ cacheSummary }}</span>
              </span>
              <span class="se-arrow" aria-hidden="true">›</span>
            </button>
          </template>

          <!-- 永久保留清单：缓存页的下一级。
               没有这个入口，用户要取消某个文件的永久保留，只能回到它原来
               所在的位置、在目录里翻出来再右键——而 Telegram 上那条消息
               可能早就找不到了，结果永久层只进不出。 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'pinned'">
            <div class="panehead">
              <button
                class="iconbtn"
                type="button"
                data-si="pinned-back"
                :aria-label="i18n.t('common.back')"
                @click="isMobile ? backMobile() : (pane = 'cache')"
              >
                <AppIcon name="arrowLeft" />
              </button>
              <span class="panetitle">{{ i18n.t('settings.pinned_title') }}</span>
            </div>

            <div v-if="pinnedLoading" class="row">
              <div class="fld desc">{{ i18n.t('settings.pinned_loading') }}</div>
            </div>
            <div v-else-if="!pinned.length" class="row">
              <div class="fld">
                <div>{{ i18n.t('settings.pinned_empty') }}</div>
                <div class="desc">{{ i18n.t('settings.pinned_empty_hint') }}</div>
              </div>
            </div>
            <div
              v-for="f in pinned"
              v-else
              :key="pinnedRowId(f)"
              class="row pinnedrow"
              data-sf="pinned_row"
            >
              <div class="fld pinnedinfo">
                <div class="pinnedplace">{{ f.name }}</div>
                <div class="desc pinnedkey" :title="f.item_id">{{ f.source }} · {{ f.item_id }}</div>
              </div>
              <div class="pinnedsize">{{ i18n.formatSize(f.used_bytes) }}</div>
              <button
                type="button"
                class="btn small"
                :data-sf-unpin="f.relative_dir"
                :disabled="unpinning === pinnedRowId(f)"
                @click="unpinOne(f)"
              >
                {{ i18n.t('settings.pinned_unpin') }}
              </button>
            </div>
          </template>

          <!-- 密文缓存：「远程位置」的二级页，左列仍高亮远程位置 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'cache'">
            <div v-if="!isMobile" class="panehead">
              <button
                class="iconbtn"
                type="button"
                data-si="cache-back"
                :aria-label="i18n.t('common.back')"
                @click="pane = 'remote'"
              >
                <AppIcon name="arrowLeft" />
              </button>
              <span class="panetitle">{{ i18n.t('settings.cache_title') }}</span>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.cache_limit') }}</label>
              <select data-sf="cache_limit" v-model.number="cfg.remote.cache_limit">
                <option v-for="o in CACHE_LIMITS" :key="o.v" :value="o.v">
                  {{ o.k.startsWith('settings.') ? i18n.t(o.k) : o.k }}
                </option>
              </select>
            </div>
            <!-- 临时层：有分母，画进度条 -->
            <div class="row">
              <label class="lb">{{ i18n.t('settings.cache_temp') }}</label>
              <div class="fld">
                <div class="cachebar" :class="{ zero: usedPct === 0 }">
                  <div class="cachebar-fill" :style="{ width: usedPct + '%' }"></div>
                </div>
                <div class="desc">{{ usedText }}</div>
                <button
                  class="btn small"
                  data-sf="cache_clear"
                  :disabled="clearing || !cacheUsage.used"
                  @click="clearCache"
                >
                  {{ clearing ? i18n.t('settings.clearing') : i18n.t('settings.cache_clear') }}
                </button>
              </div>
            </div>

            <!-- 永久层：**没有分母，所以不画进度条**（14 号文档 §8.4.1）。
                 画了条用户就会去找「上限是多少」，而答案是没有上限。
                 「不占用上面的上限」要直接写出来——那是看到两个数字时的
                 第一个疑问。 -->
            <div class="row">
              <label class="lb">{{ i18n.t('settings.cache_pinned') }}</label>
              <div class="fld">
                <div class="pinnedval" data-sf="cache_pinned">{{ pinnedText }}</div>
                <div class="desc">{{ i18n.t('settings.cache_pinned_hint') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb"></label>
              <div class="fld">
                <button
                  type="button"
                  class="btn small"
                  data-sf="pinned_manage"
                  @click="openPinnedPane"
                >
                  {{ i18n.t('settings.pinned_manage') }}
                </button>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.cache_dir') }}</label>
              <div class="fld pathrow">
                <div class="fld path">{{ cacheRoot }}</div>
                <button v-if="!isMobile" type="button" class="btn small" data-sf="cache_open" @click="openCacheDir">
                  {{ i18n.t('settings.cache_open') }}
                </button>
              </div>
            </div>
            <div class="row">
              <label class="lb"></label>
              <div class="fld">
                <label class="chk">
                  <input type="checkbox" data-sf="clear_cache_on_exit" v-model="cfg.remote.clear_cache_on_exit" />
                  {{ i18n.t('settings.clear_on_exit') }}
                </label>
                <label v-if="isMobile" class="chk">
                  <input type="checkbox" data-sf="cache_wifi_only" v-model="cfg.remote.cache_wifi_only" disabled :title="i18n.t('settings.wifi_only_soon')" />
                  <span>
                    {{ i18n.t('settings.wifi_only') }}
                    <div class="desc">{{ i18n.t('settings.wifi_only_soon') }}</div>
                  </span>
                </label>
              </div>
            </div>
            <div class="hint">
              <span aria-hidden="true">ⓘ</span>
              <span>{{ i18n.t('settings.cache_ciphertext_note') }}</span>
            </div>
          </template>

          <!-- 安全 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'security'">
            <div class="row">
              <label class="lb">{{ i18n.t('file_keys.title') }}</label>
              <div class="fld">
                <div>{{ fileKeySummary }}</div>
                <button type="button" class="btn small" data-sf="file_keys" @click="showFileKeys = true">
                  {{ i18n.t('file_keys.manage') }}
                </button>
                <div class="desc">{{ i18n.t('file_keys.settings_desc') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.auto_lock') }}</label>
              <div class="fld">
                <select data-sf="auto_lock_secs" v-model.number="cfg.security.auto_lock_secs">
                  <option v-for="s in LOCK_OPTIONS" :key="s" :value="s">{{ lockLabel(s) }}</option>
                </select>
                <div class="desc">{{ i18n.t('settings.auto_lock_desc') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.session') }}</label>
              <div class="fld">
                <div>{{ i18n.t('settings.loaded_passwords', { n: loadedCount }) }}</div>
                <button
                  type="button"
                  class="btn small"
                  data-sf="lock_now"
                  :disabled="loadedCount === 0"
                  @click="lockNow"
                >
                  {{ i18n.t('settings.lock_now_btn') }}
                </button>
              </div>
            </div>
            <div class="row" v-if="!isAndroid">
              <label class="lb" for="keepassxc-proxy-path">{{ i18n.t('settings.keepassxc_proxy') }}</label>
              <div class="fld">
                <input
                  id="keepassxc-proxy-path"
                  v-model="keepassxcProxyPath"
                  data-sf="keepassxc_proxy_path"
                  type="text"
                  autocomplete="off"
                  :placeholder="i18n.t('settings.keepassxc_proxy_placeholder')"
                />
                <div class="desc">{{ i18n.t('settings.keepassxc_proxy_desc') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.background') }}</label>
              <div class="fld">
                <label class="chk">
                  <input type="checkbox" data-sf="lock_on_background" v-model="cfg.security.lock_on_background" />
                  {{ i18n.t('settings.lock_on_background') }}
                </label>
                <div class="desc">{{ i18n.t('settings.lock_on_background_desc') }}</div>
              </div>
            </div>
            <!-- 免密解锁。只在这台电脑支持时出现——不支持时摆一个
                 灰按钮只会让人反复去点 -->
            <div class="row" v-if="dk.available">
              <label class="lb">{{ i18n.t('devicekey.enroll_title') }}</label>
              <div class="fld">
                <div v-if="dk.enrolled">
                  <div>{{ i18n.t('devicekey.enrolled') }}</div>
                  <button
                    type="button"
                    class="btn small"
                    data-sf="dk_forget"
                    :disabled="dkBusy"
                    @click="dkForget"
                  >
                    {{ i18n.t('devicekey.forget') }}
                  </button>
                </div>
                <div v-else>
                  <div class="desc">{{ i18n.t('devicekey.enroll_hint') }}</div>
                  <input
                    type="password"
                    data-sf="dk_password"
                    v-model="dkPassword"
                    autocomplete="current-password"
                    :placeholder="i18n.t('devicekey.enroll_password')"
                  />
                  <button
                    type="button"
                    class="btn small"
                    data-sf="dk_enroll"
                    :disabled="!dkPassword || dkBusy"
                    @click="dkEnroll"
                  >
                    {{ i18n.t('devicekey.enroll_submit') }}
                  </button>
                </div>
                <!-- 这两句必须都在。说错的后果不对称：第一句理解错会让
                     用户把密码设弱，第二句会让他丢数据 -->
                <div class="desc">{{ i18n.t('devicekey.warn_not_safer') }}</div>
                <div class="desc">{{ i18n.t('devicekey.warn_can_be_lost') }}</div>
                <div v-if="dkNotice" class="desc">{{ dkNotice }}</div>
              </div>
            </div>
            <div class="hint">
              <span aria-hidden="true">ⓘ</span>
              <span>{{ i18n.t('settings.recovery_hint') }}</span>
            </div>
          </template>

          <!-- 加密默认值 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'encrypt'">
            <div class="desc top">{{ i18n.t('settings.encrypt_defaults_note') }}</div>
            <div class="row">
              <label class="lb">{{ i18n.t('encrypt.strength') }}</label>
              <select data-sf="kdf_profile" v-model="cfg.defaults.kdf_profile">
                <option value="interactive">{{ i18n.t('encrypt.strength_interactive') }}</option>
                <option value="moderate">{{ i18n.t('encrypt.strength_moderate') }}</option>
                <option value="sensitive">{{ i18n.t('encrypt.strength_sensitive') }}</option>
              </select>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('encrypt.chunk_size') }}</label>
              <select data-sf="chunk_size" v-model="cfg.defaults.chunk_size">
                <option value="64K">64 KB</option>
                <option value="256K">256 KB</option>
                <option value="1M">1 MB</option>
                <option value="4M">4 MB</option>
              </select>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('encrypt.filename') }}</label>
              <div class="fld">
                <select data-sf="name_mode" v-model="cfg.defaults.name_mode">
                  <option value="encrypt">{{ i18n.t('encrypt.filename_encrypt') }}</option>
                  <option value="keep-ext">{{ i18n.t('encrypt.filename_keep_ext') }}</option>
                  <option value="plain">{{ i18n.t('encrypt.filename_plain') }}</option>
                </select>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('encrypt.compress') }}</label>
              <div class="fld">
                <label class="chk">
                  <input type="checkbox" data-sf="compress" v-model="cfg.compress.enabled" />
                  {{ i18n.t('settings.enabled_by_default') }}
                </label>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.original_action') }}</label>
              <div class="fld">
                <select data-sf="original_action" v-model="cfg.defaults.original_action">
                  <option value="keep">{{ i18n.t('settings.original_keep') }}</option>
                  <option value="trash">{{ i18n.t('settings.original_trash') }}</option>
                  <option value="delete">{{ i18n.t('encrypt.original_delete') }}</option>
                </select>
                <div class="desc">{{ i18n.t('settings.original_action_desc') }}</div>
              </div>
            </div>
          </template>

          <!-- 播放与预览 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'playback'">
            <div class="row">
              <label class="lb">{{ i18n.t('settings.thumbnails') }}</label>
              <div class="fld">
                <label class="chk">
                  <input type="checkbox" data-sf="thumbnails" v-model="cfg.ui.thumbnails" />
                  {{ i18n.t('settings.thumbnails_desc') }}
                </label>
                <div class="desc">{{ i18n.t('settings.thumbnails_hint') }}</div>
              </div>
            </div>
            <div v-if="isAndroid" class="row">
              <label class="lb">{{ i18n.t('settings.file_associations') }}</label>
              <div class="fld">
                <div class="desc">{{ i18n.t('settings.file_associations_desc') }}</div>
                <div v-if="associationLoading" class="desc">{{ i18n.t('settings.file_associations_loading') }}</div>
                <div v-else-if="!fileAssociations.length" class="desc" data-sf="file-associations-empty">
                  {{ i18n.t('settings.file_associations_empty') }}
                </div>
                <div v-for="item in fileAssociations" v-else :key="item.extension || '_no_extension'" class="assocrow" data-sf="file-association-row">
                  <div class="associnfo">
                    <strong>{{ item.extension ? `.${item.extension}` : i18n.t('settings.file_association_no_ext') }}</strong>
                    <span>{{ item.appName }}</span>
                  </div>
                  <button
                    type="button"
                    class="btn small"
                    :disabled="associationRemoving === (item.extension || '_no_extension')"
                    @click="removeFileAssociation(item)"
                  >
                    {{ i18n.t('settings.file_association_clear') }}
                  </button>
                </div>
              </div>
            </div>
          </template>

          <!-- 设备与共享 -->
          <template v-else-if="(isMobile ? mobilePane : pane) === 'devices'">
            <div class="row">
              <label class="lb">{{ i18n.t('settings.device_name') }}</label>
              <input
                type="text"
                data-sf="device_name"
                :value="cfg.serve.device_name || ''"
                @input="cfg.serve.device_name = ($event.target as HTMLInputElement).value"
              />
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.share_autostart') }}</label>
              <div class="fld">
                <label class="chk">
                  <input type="checkbox" data-sf="autostart" v-model="cfg.serve.autostart" />
                  {{ i18n.t('settings.share_autostart_desc') }}
                </label>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.paired_devices') }}</label>
              <div class="fld">
                <button class="btn small" type="button" data-sf="manage_devices" @click="openDevices">
                  {{ i18n.t('settings.manage_devices') }}
                </button>
                <div class="desc">{{ i18n.t('settings.manage_devices_desc') }}</div>
              </div>
            </div>
          </template>

          <!-- 关于 -->
          <template v-else>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.about_version') }}</label>
              <div class="fld">omy {{ aboutInfo.app_version }}</div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.about_build') }}</label>
              <div class="fld">
                <code>{{ aboutInfo.build_git || 'unknown' }}</code>
                <span class="desc">{{ aboutInfo.build_time || '' }}</span>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.about_format') }}</label>
              <div class="fld">
                <code>OMYFILE</code> v{{ aboutInfo.format_major }}.{{ aboutInfo.format_minor }}
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.about_license') }}</label>
              <div class="fld">{{ i18n.t('settings.about_license_value') }}</div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.config_file') }}</label>
              <div class="fld path">{{ paths.config }}</div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.log_dir') }}</label>
              <div class="fld">
                <div class="path">{{ paths.log || i18n.t('settings.log_none') }}</div>
                <button
                  v-if="paths.log"
                  class="btn"
                  data-sf="open-log"
                  @click="openLogDir"
                >
                  {{ i18n.t('settings.log_open') }}
                </button>
                <div class="desc">{{ i18n.t('settings.log_desc') }}</div>
              </div>
            </div>
            <div class="row">
              <label class="lb">{{ i18n.t('settings.portable') }}</label>
              <div class="fld">
                {{ paths.portable ? i18n.t('settings.portable_yes') : i18n.t('settings.portable_no') }}
                <div class="desc">{{ i18n.t('settings.portable_desc') }}</div>
              </div>
            </div>
          </template>

          <div v-if="error" class="err">{{ error }}</div>
        </section>
      </div>

      <!-- 移动端底栏：设置也是一个「tab 页」，底栏常驻，点别的 tab 直接离开设置。
           这是本 bug 的正解——之前设置是纯模态、盖住外层 pnav，二级页返回后没有
           任何能真正关掉设置层的入口，于是点别的 tab「进不去」。把底栏放进模态内、
           走 leaveTo 清干净移动导航状态再离开。 -->
      <nav v-if="isMobile" class="pnav setpnav">
        <button class="pnavi" type="button" data-si="nav-files" @click="leaveTo('files')">
          <AppIcon name="folder-open" />{{ i18n.t('nav.tab_files') }}
        </button>
        <button class="pnavi" type="button" data-si="nav-places" @click="leaveTo('places')">
          <AppIcon name="cloud" />{{ i18n.t('rplace.title') }}
        </button>
        <button class="pnavi" type="button" data-si="nav-devices" @click="leaveTo('devices')">
          <AppIcon name="radio" />{{ i18n.t('nav.tab_devices') }}
        </button>
        <button class="pnavi on" type="button" data-si="nav-settings">
          <AppIcon name="settings" />{{ i18n.t('settings.title') }}
        </button>
      </nav>
    </div>
    <FileKeysDialog v-if="showFileKeys" @close="showFileKeys = false" />
  </div>
</template>

<style scoped>
/* 永久缓存的数值：与进度条同高，视觉上两行对齐，
   但**刻意不用进度条**——它没有分母 */
.pinnedval {
  font-size: 13px;
  padding-block: 2px;
}
.assocrow {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 10px 0;
  border-bottom: 1px solid var(--border);
}
.associnfo {
  min-width: 0;
  flex: 1;
  display: flex;
  flex-direction: column;
  gap: 3px;
}
.associnfo span {
  color: var(--fg2);
  font-size: 12px;
  overflow-wrap: anywhere;
}

.mask {
  position: fixed;
  inset: 0;
  background: rgba(0, 0, 0, 0.5);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 50;
}
/* 移动端：设置铺满整屏，并**自带底栏**（.setpnav）。
   为什么不再像以前那样让外层 pnav 从底部露出：外层 pnav 的 tab 事件是发给
   设置**背后**那个内容屏的（MainScreen 的 @files 是空操作），点了根本关不掉
   设置层——这正是「二级页返回后点别的 tab 进不去」的根因。改为设置自带底栏、
   直接 emit 给 App 控制 showSettings，路径唯一且可靠。盖住外层 pnav 避免双底栏。 */
@media (--mobile) {
  .mask {
    background: none;
    z-index: 40;
  }
}
.setdlg {
  width: min(840px, 94vw);
  height: min(560px, 88vh);
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: var(--r-l);
  display: flex;
  flex-direction: column;
  overflow: hidden;
}
/* 移动端铺满：小屏上留边框只会让本就不多的空间更挤。
   底部安全区由自带的 .setpnav 处理。 */
.setdlg.mob {
  padding-block-start: max(env(safe-area-inset-top, 0px), 24px);
  width: 100vw;
  height: 100%;
  max-width: none;
  border-radius: 0;
  border: 0;
}
/* 设置自带的移动端底栏：贴底、让出安全区。与外层 pnav 同款视觉。
   必须改回文档流：它同时带着 .pnav 类，而 .pnav 是 position: fixed。
   固定定位时它不占 flex 空间，列表铺到屏幕底、最后几行（「关于」、各二级页
   的末尾选项）被底栏盖住，矮屏手机上根本滚不出来。 */
.setpnav {
  position: relative;
  inset: auto;
  flex: none;
}
.seth {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 12px 14px;
  border-bottom: 1px solid var(--border);
  background: var(--bg2);
  flex: none;
}
.sethn {
  font-size: 15px;
  font-weight: 600;
  flex: 1;
}
.close {
  margin-inline-start: auto;
}
.setbody {
  flex: 1;
  display: grid;
  grid-template-columns: 172px 1fr;
  /* 行高钉在容器高度内：auto 行会被内容撑高，滚动容器就不再滚动 */
  grid-template-rows: minmax(0, 1fr);
  min-height: 0;
}
.setbody.mob {
  grid-template-columns: 1fr;
}
.setnav {
  background: var(--bg2);
  border-inline-end: 1px solid var(--border);
  padding: 8px 6px;
  overflow: auto;
}
.snav {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  background: none;
  border: 0;
  color: var(--fg);
  padding: 8px;
  border-radius: var(--r-s);
  cursor: pointer;
  text-align: start;
  font-size: 13px;
  /* 触控目标不小于 44px：移动端虽然走列表，但桌面端触屏设备也要能点中 */
  min-height: 36px;
}
.snav:hover {
  background: var(--bg3);
}
.snav.on {
  /* 实心底 + 白字一律用 --accent-solid，不要用 --accent：后者为了在
     暗背景上当边框/图标时显眼而调亮，白字压上去实测只有 3.10。
     这是同一个错误的第三处（前两处是 .btn.primary 与 .btn.pri）。 */
  background: var(--accent-solid);
  color: #fff;
}
.pane {
  padding: 16px 18px;
  overflow: auto;
}
.row {
  display: flex;
  align-items: flex-start;
  gap: 12px;
  padding: 11px 0;
  border-bottom: 1px solid var(--border);
  flex-wrap: wrap;
}
.row:last-of-type {
  border-bottom: 0;
}
.lb {
  width: 130px;
  flex: none;
  font-size: 13px;
  padding-top: 6px;
}
.fld {
  flex: 1;
  min-width: 180px;
}
/* 手机上二级页改为上下排列：左边 130px 的标签列在 360px 宽的屏幕上只给
   控件和说明留下一半宽度，说明文字被挤成一根竖条 */
.setdlg.mob .row {
  flex-direction: column;
  align-items: stretch;
  gap: 6px;
}
.setdlg.mob .lb {
  width: auto;
  padding-top: 0;
  font-weight: 600;
}
.setdlg.mob .fld {
  min-width: 0;
}
.setdlg.mob .fld > select {
  width: 100%;
}
.proxy-settings {
  display: flex;
  flex-direction: column;
  align-items: stretch;
  gap: 8px;
  min-width: 0;
}
.proxy-settings > select,
.proxy-settings > input {
  width: 100%;
  min-width: 0;
  box-sizing: border-box;
}
.proxy-current {
  min-height: 34px;
  display: flex;
  align-items: center;
  padding: 6px 10px;
  border: 1px solid var(--border);
  border-radius: var(--r-s);
  background: var(--bg3);
  color: var(--fg2);
  overflow-wrap: anywhere;
}
.proxy-actions {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}
.proxy-actions .btn.small {
  margin-top: 0;
}
.proxy-check-result {
  font-size: 12px;
}
.proxy-check-result.ok { color: var(--ok); }
.proxy-check-result.bad { color: var(--danger); }
/* 说明文字与控件左缘对齐，不额外缩进——缩进后会比控件右移一截，
   看起来像是属于别的项 */
.desc {
  font-size: 11.5px;
  color: var(--fg2);
  margin-top: 5px;
  line-height: 1.45;
}
.desc.top {
  margin: 0 0 10px;
}
.path {
  font-size: 11.5px;
  color: var(--fg2);
  word-break: break-all;
  padding-top: 6px;
}
/* 缓存用量进度条：轨道用中性色，填充用主强调色；零占用时只留一条空轨 */
.cachebar {
  height: 8px;
  border-radius: 4px;
  background: var(--bg3);
  border: 1px solid var(--border);
  overflow: hidden;
  margin: 4px 0 6px;
}
.cachebar-fill {
  height: 100%;
  background: var(--accent);
  border-radius: 4px;
  transition: width 0.2s ease;
}
.cachebar.zero .cachebar-fill {
  background: transparent;
}
.fld .btn.small {
  margin-top: 8px;
}
.grp {
  font-size: 11px;
  color: var(--fg2);
  text-transform: uppercase;
  letter-spacing: 0.5px;
  font-weight: 600;
  margin: 18px 0 6px;
}
.hint {
  display: flex;
  gap: 8px;
  background: var(--bg2);
  border: 1px solid var(--border);
  border-radius: var(--r-s);
  padding: 10px 12px;
  font-size: 12px;
  color: var(--fg2);
  margin-top: 14px;
  line-height: 1.5;
}
/* 二级页入口：整行可点，右侧箭头提示还有下一层 */
.subentry {
  display: flex;
  align-items: center;
  gap: 10px;
  width: 100%;
  text-align: start;
  background: var(--bg2);
  border: 1px solid var(--border);
  border-radius: var(--r-s);
  padding: 12px 14px;
  margin-top: 18px;
  cursor: pointer;
  color: inherit;
}
.subentry:hover {
  border-color: var(--accent);
}
.se-ico {
  font-size: 18px;
  line-height: 1;
}
.se-body {
  display: flex;
  flex-direction: column;
  gap: 2px;
  flex: 1;
  min-width: 0;
}
.se-title {
  font-size: 13px;
  font-weight: 600;
}
.se-desc {
  font-size: 12px;
  color: var(--fg2);
}
.se-arrow {
  color: var(--fg2);
  font-size: 18px;
}
/* 缓存二级页页头（桌面端；移动端用弹窗标题栏的返回） */
.panehead {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 12px;
}
.panetitle {
  font-size: 15px;
  font-weight: 700;
}
.pathrow {
  display: flex;
  align-items: center;
  gap: 8px;
}
.pathrow .path {
  flex: 1;
  min-width: 0;
}
.chk {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 13px;
  cursor: pointer;
  min-height: 28px;
}
.err {
  color: var(--danger);
  font-size: 12.5px;
  margin-top: 12px;
}
/* 移动端主列表 */
.mlist {
  overflow: auto;
}
/* 移动设置主页的分组标题（通用 / 其余分类） */
.mgh {
  padding: 14px 12px 6px;
  font-size: 12px;
  color: var(--fg2);
  font-weight: 600;
}
/* 通用组里一行一项：标签在左、选择器在右，整行触控目标不小于 48px */
.mqrow {
  display: flex;
  align-items: center;
  gap: 11px;
  min-height: 48px;
  padding: 7px 12px;
  border-bottom: 1px solid var(--border);
}
.mqlb {
  flex: 1;
  font-size: 13.5px;
  color: var(--fg);
}
.mqrow select {
  flex: none;
  max-width: 56%;
}
.mrow {
  display: flex;
  align-items: center;
  gap: 11px;
  width: 100%;
  padding: 12px;
  /* 触控目标 ≥48px */
  min-height: 48px;
  border: 0;
  border-bottom: 1px solid var(--border);
  background: none;
  color: var(--fg);
  cursor: pointer;
  text-align: start;
}
.mri {
  width: 22px;
  text-align: center;
  flex: none;
  font-size: 15px;
}
.mrt {
  flex: 1;
  font-size: 13.5px;
}
/* 行右侧的当前值摘要（已连接位置数 / 缓存用量 / 锁定时间 / 版本） */
.mrv {
  flex: none;
  max-width: 46%;
  font-size: 12.5px;
  color: var(--fg2);
  text-align: end;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
@media (--mobile) {
  .proxy-row {
    display: block;
  }
  .proxy-row .lb {
    display: block;
    width: auto;
    padding-top: 0;
    margin-bottom: 8px;
  }
  .proxy-settings {
    width: 100%;
  }
}
.mra {
  color: var(--fg2);
  font-size: 15px;
  flex: none;
}
select,
input[type='text'] {
  background: var(--bg3);
  color: var(--fg);
  border: 1px solid var(--border);
  border-radius: var(--r-s);
  padding: 6px 9px;
  font-size: 13px;
  min-height: 34px;
  max-width: 100%;
}
</style>
