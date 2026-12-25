<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import { permissionIssueFrom } from '../feishu-permissions';
import type { FeishuPermissionIssue, FeishuPermissionReport } from '../types';
import FeishuPermissionHelp from './FeishuPermissionHelp.vue';
const props = defineProps<{ placeId?: string; name?: string; issue?: FeishuPermissionIssue }>();
const directoryLabels = { not_checked: 'feishu.directory_not_checked', readable: 'feishu.directory_readable', denied: 'feishu.directory_denied' };
const operationLabels: Record<string, string> = { list: 'feishu.operation_list', download: 'feishu.operation_download', upload: 'feishu.operation_upload', create_dir: 'feishu.operation_create_dir', delete: 'feishu.operation_delete' };
const emit = defineEmits<{ (e: 'close'): void; (e: 'reauthorize', placeId: string): void }>();
const report = ref<FeishuPermissionReport | null>(null);
const issue = ref<FeishuPermissionIssue | null>(props.issue || null);
const error = ref('');
const busy = ref(false);
let disposed = false;
let sequence = 0;
async function check() {
  if (!props.placeId || busy.value) return;
  const seq = ++sequence;
  busy.value = true; error.value = '';
  try {
    const value = await api.feishuPermissionCheck(props.placeId);
    if (!disposed && seq === sequence) { report.value = value; issue.value = value.issue || props.issue || null; }
  } catch (e) {
    if (!disposed && seq === sequence) { issue.value = permissionIssueFrom(e); error.value = issue.value ? '' : i18n.te(api.errCode(e), i18n.te('feishu_failed')); }
  } finally { if (!disposed && seq === sequence) busy.value = false; }
}
onMounted(check);
onBeforeUnmount(() => { disposed = true; sequence += 1; });
</script>
<template>
  <div class="overlay dlg-overlay" @click.self="emit('close')">
    <section class="dlg permission-dlg" data-feishu="permission-dialog">
      <h3>{{ i18n.t('feishu.permission_check') }} <span v-if="name">· {{ name }}</span></h3>
      <p v-if="busy">{{ i18n.t('feishu.checking') }}</p>
      <template v-if="report">
        <p data-feishu="directory-status">{{ i18n.t(directoryLabels[report.directory_access]) }}</p>
        <p>{{ i18n.t(report.configured_writable ? 'feishu.config_writable' : 'feishu.config_readonly') }}</p>
        <ul class="checks">
          <li v-for="item in report.checks" :key="item.operation" :data-feishu-check="item.operation">
            {{ i18n.t(operationLabels[item.operation]) }} · {{ i18n.t(item.granted ? 'feishu.scope_granted' : 'feishu.scope_missing') }}
            <small v-if="!item.granted">{{ item.required_any.join(' / ') }}</small>
          </li>
        </ul>
        <p v-if="!report.refresh_granted" class="hint">{{ i18n.t('feishu.refresh_missing') }}</p>
      </template>
      <FeishuPermissionHelp v-if="issue" :issue="issue" />
      <p class="hint">{{ i18n.t('feishu.resource_unchecked') }}</p>
      <p v-if="error" class="error">{{ error }}</p>
      <div class="acts">
        <button v-if="placeId" type="button" class="btn" data-feishu="permission-recheck" :disabled="busy" @click="check">{{ i18n.t('feishu.recheck') }}</button>
        <button v-if="placeId" type="button" class="btn pri" data-feishu="reauthorize" :disabled="busy" @click="emit('reauthorize', placeId)">{{ i18n.t('feishu.reauthorize') }}</button>
        <button type="button" class="btn" data-feishu="permission-close" @click="emit('close')">{{ i18n.t('common.close') }}</button>
      </div>
    </section>
  </div>
</template>
<style scoped>
.permission-dlg { width: min(580px, 100%); max-height: 90dvh; overflow-y: auto; }
.checks { padding-left: 18px; line-height: 1.8; }
small { display: block; color: var(--fg2); overflow-wrap: anywhere; }
.hint { color: var(--fg2); font-size: 12px; line-height: 1.5; }
.acts { display: flex; flex-wrap: wrap; justify-content: flex-end; gap: 8px; }
.error { color: var(--danger); }
@media (--mobile) { .permission-dlg { padding-bottom: calc(18px + env(safe-area-inset-bottom, 0px)); } .btn { min-height: 44px; } }
</style>
