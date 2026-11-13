<script setup lang="ts">
/** 自建应用设备授权；链接由已校验的后端返回，不在前端保留秘密。 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { permissionIssueFrom } from '../feishu-permissions';
import FeishuPermissionHelp from './FeishuPermissionHelp.vue';
import * as api from '../api';
import * as i18n from '../i18n';
import type { FeishuLoginStarted, FeishuPermissionIssue, FeishuOAuthDiagnostic } from '../types';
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
let disposed = false;
let sequence = 0;
const canStart = computed(() => !busy.value && (!!props.placeId || (!!appId.value.trim() && !!appSecret.value)));
async function start() {
  if (!canStart.value) return;
  const seq = ++sequence;
  busy.value = true;
  error.value = '';
  permissionIssue.value = null;
  oauthDiagnostic.value = null;
  const request = { placeId: props.placeId, appId: appId.value.trim(), appSecret: appSecret.value, name: name.value.trim(), rootFolder: rootFolder.value.trim(), writable: writable.value };
  appSecret.value = '';
  try {
    const result = await api.feishuLoginStart(request);
    request.appSecret = '';
    // 关闭弹窗期间 begin 仍可能完成，拿到句柄后必须取消，不留下后台授权。
    if (disposed || seq !== sequence) { await api.feishuLoginCancel(result.handle); return; }
    started.value = result;
    const id = await api.feishuLoginFinish(result.handle);
    if (!disposed && seq === sequence) { started.value = null; emit('done', id); }
  } catch (e) {
    if (!disposed && seq === sequence) {
      started.value = null;
      permissionIssue.value = permissionIssueFrom(e);
      oauthDiagnostic.value = (e as { params?: { oauth_diagnostic?: FeishuOAuthDiagnostic } })?.params?.oauth_diagnostic || null;
      error.value = permissionIssue.value ? '' : i18n.te(api.errCode(e), 'feishu_failed');
    }
  } finally {
    request.appSecret = '';
    if (seq === sequence) busy.value = false;
  }
}
async function openLink() {
  if (!started.value) return;
  try { await api.feishuAuthorizationOpen(started.value.handle); }
  catch { error.value = i18n.t('feishu.copy_hint'); }
}
async function copyLink() {
  if (!started.value) return;
  try { await navigator.clipboard.writeText(started.value.prompt.verification_uri); }
  catch { error.value = i18n.t('feishu.copy_hint'); }
}
function cancel() {
  sequence += 1;
  appSecret.value = '';
  if (started.value) void api.feishuLoginCancel(started.value.handle).catch(() => {});
  started.value = null;
  emit('cancel');
}
onMounted(() => { if (props.placeId) void start(); });
onBeforeUnmount(() => {
  disposed = true;
  appSecret.value = '';
  if (started.value) void api.feishuLoginCancel(started.value.handle).catch(() => {});
});
</script>
<template>
  <div class="overlay dlg-overlay" @click.self="cancel">
    <form class="dlg feishu-dlg" data-feishu="dialog" @submit.prevent="start">
      <h3>{{ i18n.t('feishu.title') }}</h3>
      <p class="hint">{{ i18n.t('feishu.desc') }}</p>
      <template v-if="!started && !placeId">
        <label class="field">{{ i18n.t('feishu.app_id') }}<input v-model="appId" data-feishu="app-id" :disabled="busy" autocomplete="off" /></label>
        <label class="field">{{ i18n.t('feishu.app_secret') }}<input v-model="appSecret" data-feishu="app-secret" type="password" :disabled="busy" autocomplete="off" /></label>
        <label class="field">{{ i18n.t('rplace.name') }}<input v-model="name" data-feishu="name" :disabled="busy" /></label>
        <label class="field">{{ i18n.t('feishu.root') }}<input v-model="rootFolder" data-feishu="root" :disabled="busy" :placeholder="i18n.t('feishu.root_hint')" /></label>
        <label class="choice"><input v-model="writable" data-feishu="writable" type="checkbox" :disabled="busy" />{{ i18n.t('feishu.writable') }}</label>
        <p class="hint">{{ i18n.t('feishu.permissions') }}</p>
      </template>
      <div v-if="started" class="authorize" data-feishu="waiting">
        <p>{{ i18n.t('feishu.waiting') }}</p>
        <strong>{{ started.prompt.user_code }}</strong>
        <input class="link" data-feishu="link" :value="started.prompt.verification_uri" readonly aria-label="Authorization URL" />
        <p class="hint">{{ i18n.t('feishu.no_callback') }}</p>
        <div class="acts">
          <button type="button" class="btn pri" data-feishu="open" @click="openLink">{{ i18n.t('feishu.open') }}</button>
          <button type="button" class="btn" data-feishu="copy" @click="copyLink">{{ i18n.t('feishu.copy') }}</button>
        </div>
      </div>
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
        <button v-if="!started" type="submit" class="btn pri" data-feishu="start" :disabled="!canStart">{{ busy ? i18n.t('feishu.starting') : i18n.t('feishu.authorize') }}</button>
      </div>
    </form>
  </div>
</template>
<style scoped>
.feishu-dlg { width: min(520px, 100%); }
.field { display: flex; flex-direction: column; gap: 5px; margin: 12px 0; }
.field input, .link { width: 100%; padding: 9px; color: var(--fg); background: var(--bg2); border: 1px solid var(--border); border-radius: var(--r-s); }
.hint { color: var(--fg2); font-size: 12px; line-height: 1.5; }
.choice { display: flex; gap: 8px; align-items: center; }
.authorize { display: flex; flex-direction: column; gap: 10px; }
.acts { display: flex; justify-content: flex-end; gap: 8px; margin-top: 12px; }
.error { color: var(--danger); }
@media (--mobile) { .feishu-dlg { padding-bottom: calc(18px + env(safe-area-inset-bottom, 0px)); } .btn { min-height: 44px; } }
</style>
