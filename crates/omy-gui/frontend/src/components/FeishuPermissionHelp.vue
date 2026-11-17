<script setup lang="ts">
import { computed, ref } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import type { FeishuPermissionIssue } from '../types';
const props = defineProps<{ issue: FeishuPermissionIssue }>();
const issueLabels = { application_scope: 'feishu.issue_application_scope', authorization_scope: 'feishu.issue_authorization_scope', resource: 'feishu.issue_resource' };
const message = ref('');
const showQr = ref(false);
const opening = ref(false);
// OAuth拒绝返回本次申请范围；普通API缺权限返回可替代scope，不能统一写成任选一项。
const requiredLabel = computed(() => props.issue.oauth_diagnostic ? 'feishu.app_requested' : 'feishu.required_any');
const squares = computed(() => {
  const matrix = props.issue.qr;
  if (!matrix || matrix.modules.length !== matrix.size * matrix.size) return [];
  return matrix.modules.flatMap((dark, index) => dark ? [{ x: index % matrix.size + 4, y: Math.floor(index / matrix.size) + 4 }] : []);
});
async function open() {
  if (opening.value) return;
  opening.value = true;
  message.value = i18n.t('feishu.opening_browser');
  try {
    await api.feishuPermissionOpen(props.issue.app_id, props.issue.required_any);
    message.value = '';
  } catch { message.value = i18n.t('feishu.copy_hint'); }
  finally { opening.value = false; }
}
async function copy() {
  if (!props.issue.permission_url) return;
  try { await navigator.clipboard.writeText(props.issue.permission_url); message.value = i18n.t('feishu.link_copied'); }
  catch { message.value = i18n.t('feishu.copy_hint'); }
}
</script>
<template>
  <section class="permission-help" data-feishu="permission-help">
    <p>{{ i18n.t(issueLabels[issue.kind]) }}</p>
    <p v-if="issue.required_any.length">{{ i18n.t(requiredLabel) }} <code>{{ issue.required_any.join(' / ') }}</code></p>
    <template v-if="issue.permission_url">
      <input class="link" data-feishu="permission-link" :value="issue.permission_url" readonly :aria-label="i18n.t('feishu.permission_open')" />
      <div class="acts">
        <button type="button" class="btn" data-feishu="permission-open" :disabled="opening" @click="open">{{ i18n.t('feishu.permission_open') }}</button>
        <button type="button" class="btn" data-feishu="permission-copy" @click="copy">{{ i18n.t('feishu.copy') }}</button>
        <button v-if="issue.qr" type="button" class="btn" data-feishu="permission-qr-toggle" @click="showQr = !showQr">{{ i18n.t('feishu.show_qr') }}</button>
      </div>
      <svg v-if="showQr && issue.qr" class="qr" data-feishu="permission-qr" :viewBox="`0 0 ${issue.qr.size + 8} ${issue.qr.size + 8}`" shape-rendering="crispEdges" role="img" :aria-label="i18n.t('feishu.show_qr')">
        <rect width="100%" height="100%" fill="white" />
        <rect v-for="(square, index) in squares" :key="index" :x="square.x" :y="square.y" width="1" height="1" fill="black" />
      </svg>
      <p class="hint">{{ i18n.t('feishu.permission_next') }}</p>
    </template>
    <p v-if="message" role="status">{{ message }}</p>
  </section>
</template>
<style scoped>
.permission-help { margin: 12px 0; padding: 12px; background: var(--bg2); border: 1px solid var(--border); border-radius: var(--r-s); overflow-wrap: anywhere; }
p { line-height: 1.5; margin: 8px 0; }
.link { width: 100%; padding: 9px; color: var(--fg); background: var(--bg); border: 1px solid var(--border); }
.acts { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 10px; }
.qr { display: block; width: min(280px, 100%); margin: 12px auto; }
.hint { color: var(--fg2); font-size: 12px; }
@media (--mobile) { .btn { min-height: 44px; } }
</style>
