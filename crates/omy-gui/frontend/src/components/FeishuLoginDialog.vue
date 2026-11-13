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
const manuallyChecked = ref(false);
const linkStatus = ref('');
const linkOpening = ref(false);
let disposed = false;
let sequence = 0;
const canCheck = computed(() => !busy.value && (!!appCheck.value || !!props.placeId || (!!appId.value.trim() && !!appSecret.value)));
const canStart = computed(() => !busy.value && !!appCheck.value && (appCheck.value.report.state === 'ready' || (appCheck.value.report.state === 'unavailable' && manuallyChecked.value)));
async function checkApp() {
  if (!canCheck.value) return;
  const seq = ++sequence;
  busy.value = true; error.value = ''; oauthDiagnostic.value = null; manuallyChecked.value = false;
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
    permissionIssue.value = result.report.issue;
  } catch (e) {
    if (!disposed && seq === sequence) {
      if (api.errCode(e)==='feishu_app_check_expired') {appCheck.value=null;manuallyChecked.value=false;}
      error.value=i18n.te(api.errCode(e),'feishu_failed');oauthDiagnostic.value=(e as {params?:{oauth_diagnostic?:FeishuOAuthDiagnostic}})?.params?.oauth_diagnostic || null;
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
  const request = { placeId: props.placeId, checkHandle:appCheck.value?.handle,appPermissionsChecked:manuallyChecked.value, appId: '', appSecret: '', name: '', rootFolder: '', writable: writable.value };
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
      manuallyChecked.value = false;
      permissionIssue.value = permissionIssueFrom(e);
      oauthDiagnostic.value = (e as { params?: { oauth_diagnostic?: FeishuOAuthDiagnostic } })?.params?.oauth_diagnostic || null;
      error.value = permissionIssue.value ? '' : i18n.te(api.errCode(e), 'feishu_failed');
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
    linkStatus.value = i18n.t('feishu.browser_dispatched');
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
  const scopes = appCheck.value?.report.requested_scopes || [writable.value ? 'drive:drive' : 'drive:drive:readonly'];
  await requestBrowser(() => api.feishuPermissionOpen(id,scopes));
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
onMounted(() => { if (props.placeId) void checkApp(); });
onBeforeUnmount(() => {
  disposed = true;
  appSecret.value = '';
  if (started.value) void api.feishuLoginCancel(started.value.handle).catch(() => {});
  if (appCheck.value) void api.feishuLoginCancel(appCheck.value.handle).catch(() => {});
});
</script>
<template>
  <div class="overlay dlg-overlay" @click.self="cancel">
    <form class="dlg feishu-dlg" data-feishu="dialog" @submit.prevent="appCheck ? start() : checkApp()">
      <h3>{{ i18n.t('feishu.title') }}</h3>
      <p class="hint">{{ i18n.t('feishu.desc') }}</p>
      <template v-if="!started && !appCheck && !placeId">
        <label class="field">{{ i18n.t('feishu.app_id') }}<input v-model="appId" data-feishu="app-id" :disabled="busy" autocomplete="off" /></label>
        <label class="field">{{ i18n.t('feishu.app_secret') }}<input v-model="appSecret" data-feishu="app-secret" type="password" :disabled="busy" autocomplete="off" /></label>
        <label class="field">{{ i18n.t('rplace.name') }}<input v-model="name" data-feishu="name" :disabled="busy" /></label>
        <label class="field">{{ i18n.t('feishu.root') }}<input v-model="rootFolder" data-feishu="root" :disabled="busy" :placeholder="i18n.t('feishu.root_hint')" /></label>
        <label class="choice"><input v-model="writable" data-feishu="writable" type="checkbox" :disabled="busy" />{{ i18n.t('feishu.writable') }}</label>
        <p class="hint">{{ i18n.t('feishu.permissions') }}</p>
        <button type="button" class="btn" data-feishu="setup-open" :disabled="!appId.trim() || busy || linkOpening" @click="openAppPermission">{{ i18n.t('feishu.permission_open') }}</button>
      </template>
      <section v-if="appCheck" class="hint" data-feishu="app-check">
        <p>{{ i18n.t(`feishu.app_state_${appCheck.report.state}`) }}</p>
        <p>{{ i18n.t(`feishu.app_reason_${appCheck.report.reason}`) }}</p>
        <p>{{ i18n.t('feishu.app_requested') }} <code>{{ appCheck.report.requested_scopes.join(' / ') }}</code></p>
        <p v-if="appCheck.report.state !== 'unavailable'">{{ i18n.t('feishu.app_enabled') }} <code>{{ appCheck.report.enabled_user_scopes.join(' / ') || i18n.t('feishu.app_none') }}</code></p>
        <p v-if="appCheck.report.refresh_enabled === null">{{ i18n.t('feishu.refresh_unchecked') }}</p>
        <p v-if="appCheck.report.refresh_enabled === false">{{ i18n.t('feishu.refresh_missing') }}</p>
        <input class="link" :value="appCheck.report.permission_url" readonly :aria-label="i18n.t('feishu.permission_open')" />
        <p>HTTP {{ appCheck.report.http_status }} / {{ appCheck.report.code }}</p>
        <button type="button" class="btn" data-feishu="app-permission-open" :disabled="linkOpening" @click="openAppPermission">{{ i18n.t('feishu.permission_open') }}</button>
        <label v-if="appCheck.report.state === 'unavailable'" class="choice"><input v-model="manuallyChecked" data-feishu="app-manual" type="checkbox" />{{ i18n.t('feishu.app_manual_checked') }}</label>
        <p>{{ i18n.t('feishu.app_boundary') }}</p>
      </section>
      <div v-if="started" class="authorize" data-feishu="waiting">
        <p>{{ i18n.t('feishu.waiting') }}</p>
        <strong>{{ started.prompt.user_code }}</strong>
        <input class="link" data-feishu="link" :value="started.prompt.verification_uri" readonly aria-label="Authorization URL" />
        <p class="hint">{{ i18n.t('feishu.no_callback') }}</p>
        <div class="acts">
          <button type="button" class="btn pri" data-feishu="open" :disabled="linkOpening" @click="openLink">{{ i18n.t('feishu.open') }}</button>
          <button type="button" class="btn" data-feishu="copy" @click="copyLink">{{ i18n.t('feishu.copy') }}</button>
        </div>
      </div>
      <p v-if="linkStatus" class="hint" data-feishu="link-status" role="status">{{ linkStatus }}</p>
      <FeishuPermissionHelp v-if="permissionIssue" :issue="permissionIssue" />
      <p v-if="error" class="error" data-feishu="error">{{ error }}</p>
      <section v-if="oauthDiagnostic" class="hint" data-feishu="oauth-diagnostic" role="status">
        <p>{{ i18n.t('feishu.oauth_stage') }} {{ i18n.t(`feishu.stage_${oauthDiagnostic.stage}`) }}</p>
        <p>{{ i18n.t(`feishu.reason_${oauthDiagnostic.reason}`) }}</p>
        <p>{{ i18n.t('feishu.oauth_codes') }} <code>{{ oauthDiagnostic.reason }} / HTTP {{ oauthDiagnostic.http_status }} / {{ oauthDiagnostic.code }}</code></p>
        <p>{{ i18n.t('feishu.oauth_boundary') }}</p>
      </section>
      <div class="acts">
        <button type="button" class="btn" data-feishu="cancel" @click="cancel">{{ i18n.t('common.cancel') }}</button>
        <button v-if="!started" type="button" class="btn" data-feishu="app-check-button" :disabled="!canCheck" @click="checkApp">{{ busy && !started ? i18n.t('feishu.app_checking') : i18n.t(appCheck ? 'feishu.recheck' : 'feishu.app_check') }}</button>
        <button v-if="!started && appCheck" type="submit" class="btn pri" data-feishu="start" :disabled="!canStart">{{ i18n.t('feishu.authorize') }}</button>
      </div>
    </form>
  </div>
</template>
<style scoped>
.feishu-dlg { width: min(520px, 100%); max-height: 90dvh; overflow-y: auto; }
.field { display: flex; flex-direction: column; gap: 5px; margin: 12px 0; }
.field input, .link { width: 100%; padding: 9px; color: var(--fg); background: var(--bg2); border: 1px solid var(--border); border-radius: var(--r-s); }
.hint { color: var(--fg2); font-size: 12px; line-height: 1.5; }
.choice { display: flex; gap: 8px; align-items: center; }
.authorize { display: flex; flex-direction: column; gap: 10px; }
.acts { display: flex; justify-content: flex-end; gap: 8px; margin-top: 12px; }
.error { color: var(--danger); }
@media (--mobile) { .feishu-dlg { padding-bottom: calc(18px + env(safe-area-inset-bottom, 0px)); } .btn { min-height: 44px; } }
</style>
