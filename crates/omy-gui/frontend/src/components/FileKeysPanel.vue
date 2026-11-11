<script setup lang="ts">
import { ref, onMounted } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import type { FileKeyInfo, FileKeyRequest } from '../types';
import { askConfirm, askPassword, askText } from '../ask';
import { state, reload, reloadRemoteDir, reloadRemote, setNotice, lock } from '../store';

const keys = ref<FileKeyInfo[]>([]);
const name = ref('');
const publicText = ref('');
const busy = ref(false);
const error = ref('');
async function refresh() { keys.value = await api.fileKeyList(); }
onMounted(() => refresh().catch((e) => { error.value = i18n.te(api.errCode(e)); }));
async function run(req: FileKeyRequest) {
  if (busy.value) return;
  busy.value = true;
  error.value = '';
  try {
    // 锁定走既有完整收尾，避免仍开着的预览、容器或云盘句柄保留访问。
    if (req.action === 'lock' || req.action === 'remove') await lock();
    await api.fileKeyManage(req);
    await refresh();
    state.credentials = await api.credentialCount();
    if (req.action === 'unlock' || req.action === 'lock' || req.action === 'remove') {
      if (state.remotePlace) await reloadRemoteDir();
      else if (state.remoteMode) await reloadRemote();
      else if (state.cwd) {
        await api.scanDirectory(state.cwd, true);
        await reload();
      }
    }
    setNotice(i18n.t('file_keys.saved'));
  } catch (e) { error.value = i18n.te(api.errCode(e)); }
  finally { busy.value = false; req.password = ''; }
}
async function copy(key: FileKeyInfo) {
  try { await navigator.clipboard.writeText(key.public_key); }
  catch { error.value = i18n.t('file_keys.copy_failed'); }
}
async function backup(key: FileKeyInfo) {
  const path = await api.fileKeyPickBackup(true, i18n.t('file_keys.export'));
  if (!path) return;
  let password = await askPassword({ title: i18n.t('file_keys.backup_password'), message: i18n.t('file_keys.backup_hint') });
  if (!password) return;
  let again = await askPassword({ title: i18n.t('encrypt.password_again') });
  if (password !== again) { password = ''; again = ''; error.value = i18n.t('encrypt.password_mismatch'); return; }
  await run({ action: 'export_private', id: key.id, path, password });
  password = ''; again = '';
}
async function importBackup() {
  const path = await api.fileKeyPickBackup(false, i18n.t('file_keys.import_private'));
  if (!path) return;
  const label = name.value.trim() || await askText({ title: i18n.t('file_keys.name') });
  if (!label) return;
  let password = await askPassword({ title: i18n.t('file_keys.backup_password') });
  if (!password) return;
  await run({ action: 'import_private', name: label, path, password });
  password = '';
}
async function remove(key: FileKeyInfo) {
  if (await askConfirm({ title: i18n.t('file_keys.remove'), message: i18n.t('file_keys.remove_hint'), danger: true })) {
    await run({ action: 'remove', id: key.id });
  }
}
</script>

<template>
  <section class="file-keys-panel">
    <h4>{{ i18n.t('file_keys.title') }}</h4>
    <p class="desc">{{ i18n.t('file_keys.explain') }}</p>
    <p class="desc">{{ i18n.t('file_keys.local_protection') }}</p>
    <p v-if="error" class="error" role="alert">{{ error }}</p>
    <label>{{ i18n.t('file_keys.name') }}<input v-model="name" data-fk="name" maxlength="128" autocomplete="off" /></label>
    <div class="actions">
      <button type="button" class="btn small" data-fk="generate" :disabled="busy || !name.trim()" @click="run({ action: 'generate', name })">{{ i18n.t('file_keys.generate') }}</button>
      <button type="button" class="btn small" data-fk="import-backup" :disabled="busy" @click="importBackup">{{ i18n.t('file_keys.import_private') }}</button>
    </div>
    <label>{{ i18n.t('file_keys.public_key') }}<textarea v-model="publicText" data-fk="public" rows="2" spellcheck="false" /></label>
    <button type="button" class="btn small" data-fk="import-public" :disabled="busy || !name.trim() || !publicText.trim()" @click="run({ action: 'import_public', name, public_key: publicText })">{{ i18n.t('file_keys.import_public') }}</button>
    <div v-for="key in keys" :key="key.id" class="key-card">
      <strong>{{ key.name }}</strong>
      <span class="desc">{{ i18n.t(key.has_private_key ? (key.unlocked ? 'file_keys.unlocked' : 'file_keys.locked') : 'file_keys.public_only') }}</span>
      <code>{{ key.public_key }}</code>
      <div class="actions">
        <button type="button" class="btn small" data-fk="copy" @click="copy(key)">{{ i18n.t('file_keys.copy_public') }}</button>
        <button v-if="key.has_private_key" type="button" class="btn small" data-fk="unlock" :disabled="busy" @click="run({ action: key.unlocked ? 'lock' : 'unlock', id: key.id })">{{ i18n.t(key.unlocked ? 'file_keys.lock' : 'file_keys.unlock') }}</button>
        <button v-if="key.has_private_key" type="button" class="btn small" data-fk="export" :disabled="busy" @click="backup(key)">{{ i18n.t('file_keys.export') }}</button>
        <button type="button" class="btn small" data-fk="remove" :disabled="busy" @click="remove(key)">{{ i18n.t('file_keys.remove') }}</button>
      </div>
    </div>
  </section>
</template>
<style scoped>
.file-keys-panel { width: 100%; padding: 12px 0; }
.file-keys-panel label { display: grid; gap: 6px; margin: 12px 0; }
.file-keys-panel input, .file-keys-panel textarea { width: 100%; box-sizing: border-box; }
.actions { display: flex; flex-wrap: wrap; gap: 8px; margin: 10px 0; }
.key-card { padding: 12px 0; border-top: 1px solid var(--border); }
.key-card code { display: block; overflow-wrap: anywhere; margin: 8px 0; font-size: 12px; }
.key-card .desc { margin-left: 8px; }
.error { color: var(--danger); }
</style>
