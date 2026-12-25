<script setup lang="ts">
/** 自建应用设备授权；链接由已校验的后端返回，不在前端保留秘密。 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { permissionIssueFrom } from '../feishu-permissions';
import FeishuPermissionHelp from './FeishuPermissionHelp.vue';
import * as api from '../api';
import * as i18n from '../i18n';
import type { FeishuLoginStarted, FeishuPermissionIssue, FeishuOAuthDiagnostic, FeishuAppPreflight } from '../types';
const props = defineProps<{ placeId?: string }>();
const emit = defineEmits<{ (e: 'done', id: string): void; (e: 'cancel'): void }>();
const appId = ref('');
const appSecret = ref('');
const name = ref('');
const rootFolder = ref('');
const writable = ref(false);
const busy = ref(false);
const error = ref('');
const permissionIssue = ref<FeishuPermissionIssue | null>(null);
const oauthDiagnostic = ref<FeishuOAuthDiagnostic | null>(null);
const started = ref<FeishuLoginStarted | null>(null);
const appCheck = ref<{handle:string;report:FeishuAppPreflight} | null>(null);
const linkStatus = ref('');
const linkOpening = ref(false);
let disposed = false;
let sequence = 0;
/** 上次检查完成的时刻；自动复查时让用户知道结果是新的，不是停在旧状态。 */
const checkedAt = ref('');
/** 用户从这里去了飞书后台：回到窗口时自动复查一次，不用再找「重新检查」按钮。 */
let awaitingReturn = false;
const canCheck = computed(() => !busy.value && (!!appCheck.value || !!props.placeId || (!!appId.value.trim() && !!appSecret.value)));
const canStart = computed(() => !busy.value && !!appCheck.value && appCheck.value.report.reason !== 'app_unavailable');
const ready = computed(() => appCheck.value?.report.state === 'ready');
/** 工作权限逐项列出；`offline_access` 只决定能否长期保持登录，不进清单。
 *
 * 与 omy-remote `permissions::operation_of`（CLI 用）是同一张表，**新增工作 scope 时两边都要改**。 */
const SCOPE_OPERATION: Record<string, string> = {
  'space:document:retrieve': 'list',
  'drive:file:download': 'download',
  'drive:file:upload': 'upload',
  'space:folder:create': 'create_dir',
  'space:document:delete': 'delete',
  'drive:drive.metadata:readonly': 'root_meta',
};
const scopeRows = computed(() => {
  const r = appCheck.value?.report;
  if (!r) return [];
  // 查不到清单时不能显示 ✕：那会被读成「确认没开通」，而实际是「还不知道」
  const known = r.state !== 'unavailable';
  return r.requested_scopes.filter((s) => s !== 'offline_access').map((scope) => ({
    scope,
    label: SCOPE_OPERATION[scope] ? i18n.t(`feishu.operation_${SCOPE_OPERATION[scope]}`) : scope,
    granted: known ? r.enabled_user_scopes.includes(scope) : null,
  }));
});
async function checkApp() {
  if (!canCheck.value) return;
  const seq = ++sequence;
  busy.value = true; error.value = ''; oauthDiagnostic.value = null;
  const request = {placeId:props.placeId,checkHandle:appCheck.value?.handle,appId:appId.value.trim(),appSecret:appSecret.value,name:name.value.trim(),rootFolder:rootFolder.value.trim(),writable:writable.value};
  // 复查失败不能继续沿用旧的通过结果；短期凭据句柄由后端一次取走。
  appCheck.value = null;
  permissionIssue.value = null;
  linkStatus.value = '';
  appSecret.value = '';
  try {
    const result = await api.feishuAppCheck(request);
    if (disposed || seq !== sequence) {await api.feishuLoginCancel(result.handle);return;}
    appCheck.value = result;
    // 缺项已经逐条列在清单里，再显示一份 FeishuPermissionHelp 就是同一件事说两遍
    permissionIssue.value = null;
    checkedAt.value = new Date().toLocaleTimeString();
    if (result.report.state === 'ready') awaitingReturn = false;
  } catch (e) {
    if (!disposed && seq === sequence) {
      if (api.errCode(e)==='feishu_app_check_expired') {appCheck.value=null;}
      error.value=i18n.te(api.errCode(e),i18n.te('feishu_failed'));oauthDiagnostic.value=(e as {params?:{oauth_diagnostic?:FeishuOAuthDiagnostic}})?.params?.oauth_diagnostic || null;
    }
  } finally {request.appSecret=''; if (seq===sequence) busy.value=false;}
}
async function start() {
  if (!canStart.value) return;
  const seq = ++sequence;
  busy.value = true;
  error.value = '';
  permissionIssue.value = null;
  oauthDiagnostic.value = null;
  const request = { placeId: props.placeId, checkHandle:appCheck.value?.handle, appId: '', appSecret: '', name: '', rootFolder: '', writable: writable.value };
  appSecret.value = '';
  appCheck.value = null;
  try {
    const result = await api.feishuLoginStart(request);
    request.appSecret = '';
    // 关闭弹窗期间 begin 仍可能完成，拿到句柄后必须取消，不留下后台授权。
    if (disposed || seq !== sequence) { await api.feishuLoginCancel(result.handle); return; }
    appCheck.value = null;
    started.value = result;
    const id = await api.feishuLoginFinish(result.handle);
    if (!disposed && seq === sequence) { started.value = null; emit('done', id); }
  } catch (e) {
    if (!disposed && seq === sequence) {
      started.value = null;
      permissionIssue.value = permissionIssueFrom(e);
      oauthDiagnostic.value = (e as { params?: { oauth_diagnostic?: FeishuOAuthDiagnostic } })?.params?.oauth_diagnostic || null;
      error.value = permissionIssue.value ? '' : i18n.te(api.errCode(e), i18n.te('feishu_failed'));
    }
  } finally {
    request.appSecret = '';
    if (seq === sequence) busy.value = false;
  }
}
async function requestBrowser(action: () => Promise<void>) {
  if (linkOpening.value) return;
  linkOpening.value = true;
  error.value = '';
  linkStatus.value = i18n.t('feishu.opening_browser');
  try {
    await action();
    linkStatus.value = '';
  } catch { linkStatus.value = ''; error.value = i18n.te('feishu_open_failed'); }
  finally { linkOpening.value = false; }
}
async function openLink() {
  if (!started.value) return;
  const handle = started.value.handle;
  await requestBrowser(() => api.feishuAuthorizationOpen(handle));
}
async function openAppPermission() {
  const id = appCheck.value?.report.app_id || appId.value.trim();
  // 有检查句柄时让后端用它算好的链接：是否要带上「读取应用信息」管理权限取决于检查原因
  const handle = appCheck.value?.handle;
  await requestBrowser(() => api.feishuPermissionOpen(id, [], writable.value, handle));
  if (!error.value) awaitingReturn = true;
}
/** 回到表单改应用信息。句柄作废，Secret 需要重填——前端从不保留它。 */
function editApp() {
  sequence += 1;
  if (appCheck.value) void api.feishuLoginCancel(appCheck.value.handle).catch(() => {});
  appCheck.value = null;
  awaitingReturn = false;
  busy.value = false;
}
/** 从飞书后台切回来时自动复查。只在用户确实点过「开通」后触发，避免每次切窗口都发请求。 */
function onReturn() {
  if (document.visibilityState === 'hidden' || !awaitingReturn || busy.value || started.value) return;
  if (!appCheck.value || ready.value) return;
  void checkApp();
}
async function copyLink() {
  if (!started.value) return;
  try { await navigator.clipboard.writeText(started.value.prompt.verification_uri);linkStatus.value=i18n.t('feishu.link_copied'); }
  catch { error.value = i18n.t('feishu.copy_hint'); }
}
function cancel() {
  sequence += 1;
  appSecret.value = '';
  if (started.value) void api.feishuLoginCancel(started.value.handle).catch(() => {});
  if (appCheck.value) void api.feishuLoginCancel(appCheck.value.handle).catch(() => {});
  appCheck.value = null;
  started.value = null;
  emit('cancel');
}
onMounted(() => {
  if (props.placeId) void checkApp();
  window.addEventListener('focus', onReturn);
  document.addEventListener('visibilitychange', onReturn);
});
onBeforeUnmount(() => {
  disposed = true;
  window.removeEventListener('focus', onReturn);
  document.removeEventListener('visibilitychange', onReturn);
  appSecret.value = '';
  if (started.value) void api.feishuLoginCancel(started.value.handle).catch(() => {});
  if (appCheck.value) void api.feishuLoginCancel(appCheck.value.handle).catch(() => {});
});
</script>
<template>
  <div class="overlay dlg-overlay" @click.self="cancel">
    <form class="dlg feishu-dlg" data-feishu="dialog" @submit.prevent="appCheck ? start() : checkApp()">
      <h3>{{ i18n.t('feishu.title') }}</h3>
      <p class="fhint">{{ i18n.t('feishu.desc') }}</p>
      <template v-if="!started && !appCheck && !placeId">
        <div class="field">
          <label class="flabel" for="fs-app-id">{{ i18n.t('feishu.app_id') }}</label>
          <input id="fs-app-id" v-model="appId" type="text" data-feishu="app-id" :disabled="busy" autocomplete="off" spellcheck="false" placeholder="cli_..." />
        </div>
        <div class="field">
          <label class="flabel" for="fs-app-secret">{{ i18n.t('feishu.app_secret') }}</label>
          <input id="fs-app-secret" v-model="appSecret" type="password" data-feishu="app-secret" :disabled="busy" autocomplete="off" />
        </div>
        <div class="field">
          <label class="flabel" for="fs-name">{{ i18n.t('rplace.name') }}</label>
          <input id="fs-name" v-model="name" type="text" data-feishu="name" :disabled="busy" />
        </div>
        <div class="field">
          <label class="flabel" for="fs-root">{{ i18n.t('feishu.root') }}</label>
          <input id="fs-root" v-model="rootFolder" type="text" data-feishu="root" :disabled="busy" :placeholder="i18n.t('feishu.root_hint')" />
        </div>
        <label class="radio">
          <input v-model="writable" data-feishu="writable" type="checkbox" :disabled="busy" />
          <span>{{ i18n.t('feishu.writable') }}<div class="d">{{ i18n.t('feishu.permissions') }}</div></span>
        </label>
        <div class="setup">
          <span class="fhint">{{ i18n.t('feishu.setup_hint') }}</span>
          <button type="button" class="btn small" data-feishu="setup-open" :disabled="!appId.trim() || busy || linkOpening" @click="openAppPermission">{{ i18n.t('feishu.permission_open') }}</button>
        </div>
      </template>
      <section v-if="appCheck && !started" class="check" data-feishu="app-check">
        <div class="check-head">
          <span class="tag" :class="ready ? 'ok' : 'warn'">{{ i18n.t(`feishu.app_state_${appCheck.report.state}`) }}</span>
          <span v-if="checkedAt" class="fhint when">{{ i18n.t('feishu.checked_at') }} {{ checkedAt }}</span>
          <button v-if="!placeId" type="button" class="linkbtn" data-feishu="edit" :disabled="busy" @click="editApp">{{ i18n.t('feishu.edit_app') }}</button>
        </div>
        <p class="fhint">{{ i18n.t(`feishu.app_reason_${appCheck.report.reason}`) }}</p>
        <!-- 查不到清单时数值码是唯一的排查线索，不能只在日志里 -->
        <p v-if="appCheck.report.state === 'unavailable' && appCheck.report.code" class="fhint" data-feishu="check-code">{{ i18n.t('feishu.oauth_codes') }} <code>{{ appCheck.report.code }}</code></p>
        <ul class="scopes">
          <li v-for="row in scopeRows" :key="row.scope" :data-feishu-scope="row.scope">
            <span class="mark" :class="row.granted === true ? 'ok' : row.granted === false ? 'no' : 'unk'">{{ row.granted === true ? '✓' : row.granted === false ? '✕' : '?' }}</span>
            <span class="nm">{{ row.label }}<code>{{ row.scope }}</code></span>
          </li>
        </ul>
        <p v-if="appCheck.report.refresh_enabled === false" class="fhint">{{ i18n.t('feishu.refresh_missing') }}</p>
        <p v-if="!ready" class="fhint">{{ i18n.t('feishu.auto_recheck') }}</p>
      </section>
      <div v-if="started" class="authorize" data-feishu="waiting">
        <p>{{ i18n.t('feishu.waiting') }}</p>
        <strong class="code">{{ started.prompt.user_code }}</strong>
        <p class="fhint">{{ i18n.t('feishu.no_callback') }}</p>
        <div class="acts">
          <button type="button" class="btn" data-feishu="copy" @click="copyLink">{{ i18n.t('feishu.copy') }}</button>
          <button type="button" class="btn pri" data-feishu="open" :disabled="linkOpening" @click="openLink">{{ i18n.t('feishu.open') }}</button>
        </div>
      </div>
      <p v-if="linkStatus" class="fhint" data-feishu="link-status" role="status">{{ linkStatus }}</p>
      <FeishuPermissionHelp v-if="permissionIssue" :issue="permissionIssue" />
      <p v-if="error" class="ferr" data-feishu="error">{{ error }}</p>
      <section v-if="oauthDiagnostic" class="diag" data-feishu="oauth-diagnostic" role="status">
        <p>{{ i18n.t('feishu.oauth_stage') }} {{ i18n.t(`feishu.stage_${oauthDiagnostic.stage}`) }}</p>
        <p>{{ i18n.t(`feishu.reason_${oauthDiagnostic.reason}`) }}</p>
        <p v-if="oauthDiagnostic.code" data-feishu="error-code">{{ i18n.t('feishu.oauth_codes') }} <code>{{ oauthDiagnostic.code }}</code></p>
        <button v-if="oauthDiagnostic.reason === 'invalid_scope' && appId" type="button" class="btn small" :disabled="linkOpening" data-feishu="error-permission-open" @click="openAppPermission">{{ i18n.t('feishu.permission_open') }}</button>
      </section>
      <div class="acts">
        <button type="button" class="btn" data-feishu="cancel" @click="cancel">{{ i18n.t('common.cancel') }}</button>
        <template v-if="!started && appCheck">
          <button type="button" class="btn" data-feishu="app-check-button" :disabled="!canCheck" @click="checkApp">{{ busy ? i18n.t('feishu.app_checking') : i18n.t('feishu.recheck') }}</button>
          <!-- 未就绪时主按钮是「去开通」；授权降为次要但不完全挡住：飞书设备页也能顺带开通 -->
          <button v-if="!ready" type="button" class="btn pri" data-feishu="app-permission-open" :disabled="linkOpening" @click="openAppPermission">{{ i18n.t('feishu.permission_open') }}</button>
          <button type="submit" class="btn" :class="{ pri: ready }" data-feishu="start" :disabled="!canStart">{{ i18n.t(ready ? 'feishu.authorize' : 'feishu.authorize_anyway') }}</button>
        </template>
        <button v-else-if="!started" type="button" class="btn pri" data-feishu="app-check-button" :disabled="!canCheck" @click="checkApp">{{ busy ? i18n.t('feishu.app_checking') : i18n.t('feishu.app_check') }}</button>
      </div>
    </form>
  </div>
</template>
<style scoped>
.feishu-dlg { width: min(520px, 100%); max-height: 90dvh; overflow-y: auto; }
.setup { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-top: 12px; padding: 10px 12px; background: var(--bg2); border: 1px solid var(--border); border-radius: var(--r-m); }
.setup .fhint { margin: 0; }
.check { margin-top: 8px; }
.check-head { display: flex; align-items: center; gap: 10px; }
.check-head .when { margin: 0; }
.linkbtn { margin-inline-start: auto; background: none; border: none; padding: 0; color: var(--accent); font-size: 12px; cursor: pointer; }
.scopes { list-style: none; margin: 12px 0 0; padding: 0; border: 1px solid var(--border); border-radius: var(--r-m); }
.scopes li { display: flex; align-items: center; gap: 10px; padding: 8px 12px; font-size: 13px; }
.scopes li + li { border-top: 1px solid var(--border); }
.scopes .nm { display: flex; flex-direction: column; min-width: 0; }
.scopes code { font-size: 11px; color: var(--fg2); overflow-wrap: anywhere; }
.mark { width: 18px; text-align: center; font-weight: 600; flex: 0 0 auto; }
.mark.ok { color: var(--ok); }
.mark.no { color: var(--danger); }
.mark.unk { color: var(--fg2); }
.authorize { display: flex; flex-direction: column; align-items: center; gap: 8px; text-align: center; margin-top: 8px; }
.authorize .code { font-size: 22px; letter-spacing: 3px; font-family: var(--mono, ui-monospace, monospace); }
.diag { margin-top: 10px; font-size: 12px; color: var(--fg2); line-height: 1.5; }
.diag p { margin: 2px 0; }
.acts { display: flex; justify-content: flex-end; gap: 8px; margin-top: 16px; flex-wrap: wrap; }
@media (--mobile) { .feishu-dlg { padding-bottom: calc(18px + env(safe-area-inset-bottom, 0px)); } .btn { min-height: 44px; } .setup { flex-direction: column; align-items: stretch; } }
</style>
