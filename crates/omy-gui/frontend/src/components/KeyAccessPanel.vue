<script setup lang="ts">
import { ref, computed, onMounted } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import { askConfirm } from '../ask';
import type { FileKeyInfo } from '../types';
const props = defineProps<{ path: string; disabled?: boolean }>();
const keys = ref<FileKeyInfo[]>([]);
const selected = ref<string[]>([]);
const extra = ref('');
const loaded = ref(false);
const busy = ref(false);
const error = ref('');
const failedPaths = ref<string[]>([]);
const notice = ref('');
const publicKeys = computed(() => [...new Set([...selected.value, ...extra.value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean)])]);
async function load() {
  busy.value = true; error.value = ''; notice.value = ''; failedPaths.value = [];
  try {
    keys.value = await api.fileKeyList();
    const current = await api.fileKeyAccess(props.path);
    const saved = new Set(keys.value.map((key) => key.public_key));
    selected.value = current.filter((key) => saved.has(key));
    extra.value = current.filter((key) => !saved.has(key)).join('\n');
    loaded.value = true;
  } catch (e) { loaded.value = false; error.value = i18n.te(api.errCode(e)); }
  finally { busy.value = false; }
}
onMounted(load);
async function save() {
  if (!loaded.value || busy.value || props.disabled || publicKeys.value.length > 8) return;
  if (!await askConfirm({ title: i18n.t('file_keys.save_access'), message: i18n.t('file_keys.access_hint'), danger: publicKeys.value.length === 0 })) return;
  busy.value = true; error.value = ''; notice.value = ''; failedPaths.value = [];
  try {
    await api.fileKeyAccess(props.path, true, publicKeys.value);
    notice.value = i18n.t('file_keys.access_saved');
  } catch (e) {
    error.value = i18n.te(api.errCode(e));
    // 整树可部分成功：显示真实失败路径，不能只报数量掩盖哪些仍保留旧访问。
    const detail = e as { params?: { files?: Array<[string, string]> } };
    failedPaths.value = detail?.params?.files?.map(([path]) => path) || [];
  } finally { busy.value = false; }
}
</script>
<template>
  <section class="key-access-panel">
    <h4>{{ i18n.t('file_keys.access') }}</h4>
    <p class="fhint">{{ i18n.t('file_keys.access_hint') }}</p>
    <button type="button" class="btn small" data-fk="load-access" :disabled="busy || disabled" @click="load">{{ i18n.t('file_keys.load_access') }}</button>
    <template v-if="loaded">
      <label v-for="key in keys" :key="key.id" class="chk">
        <input v-model="selected" type="checkbox" data-fk="access-public" :value="key.public_key" :disabled="busy || disabled" />{{ key.name }}
      </label>
      <textarea v-model="extra" data-fk="access-extra" :disabled="busy || disabled" rows="3" spellcheck="false" :placeholder="i18n.t('file_keys.paste_public')" />
      <div class="fhint">{{ publicKeys.length }} / 8</div>
      <p v-if="publicKeys.length > 8" class="ferr">{{ i18n.t('file_keys.limit') }}</p>
      <button type="button" class="btn small" data-fk="save-access" :disabled="busy || disabled || publicKeys.length > 8" @click="save">{{ i18n.t('file_keys.save_access') }}</button>
    </template>
    <p v-if="error" class="ferr" role="alert">{{ error }}</p>
    <ul v-if="failedPaths.length"><li v-for="path in failedPaths" :key="path">{{ path }}</li></ul>
    <p v-if="notice" role="status">{{ notice }}</p>
  </section>
</template>
<style scoped>
.key-access-panel { margin: 16px 0; border-top: 1px solid var(--border); padding-top: 12px; }
.key-access-panel textarea { width: 100%; box-sizing: border-box; margin: 8px 0; }
</style>
