<script setup lang="ts">
/** 公钥与私钥管理。
 *
 * 从设置页的「安全」里点「管理」打开。以前这块直接铺在设置页最上面：常驻的
 * 名称输入框、公钥文本框、每把钥匙一排五个按钮和整串公钥原文，把设置页原有
 * 的行布局整个挤乱了，也看不出先做什么。现在分成「我的密钥对」与「公钥」两组，
 * 空的时候只给一句说明和一个按钮。 */
import { computed, onMounted, ref } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import type { FileKeyInfo, FileKeyRequest } from '../types';
import { askConfirm, askPassword, askText } from '../ask';
import { state, reload, reloadRemoteDir, reloadRemote, setNotice, lock } from '../store';
import { fileKeys, refreshFileKeys, shortFingerprint } from '../file-keys';
import PublicKeyAddDialog from './PublicKeyAddDialog.vue';

const emit = defineEmits<{ (e: 'close'): void }>();

const busy = ref(false);
const error = ref('');
const adding = ref(false);
/** 刚创建的密钥对：私钥只在本机，立即提示备份 */
const justCreated = ref<FileKeyInfo | null>(null);

const mine = computed(() => fileKeys.value.filter((k) => k.has_private_key));
const others = computed(() => fileKeys.value.filter((k) => !k.has_private_key));

onMounted(() => refreshFileKeys().catch((e) => { error.value = i18n.te(api.errCode(e)); }));

async function run(req: FileKeyRequest): Promise<FileKeyInfo | null | undefined> {
  if (busy.value) return undefined;
  busy.value = true;
  error.value = '';
  try {
    const result = await api.fileKeyManage(req);
    await refreshFileKeys();
    return result;
  } catch (e) {
    error.value = i18n.te(api.errCode(e));
    return undefined;
  } finally {
    busy.value = false;
    req.password = '';
  }
}

async function create() {
  const name = await askText({ title: i18n.t('file_keys.create'), message: i18n.t('file_keys.create_hint'), placeholder: i18n.t('file_keys.name_placeholder') });
  if (!name) return;
  const created = await run({ action: 'generate', name });
  if (created) justCreated.value = created;
}

/** 装载私钥后刷新当前视图，让用这把私钥能开的文件立即显示为已解锁。
 *
 * 只刷新当前目录，不递归扫描：以前这里调 `scanDirectory(cwd, true)`，站在主目录
 * 时会把整棵树扫一遍，扫描期间一直占着会话锁，那段时间点开任何目录都卡住。 */
async function load(key: FileKeyInfo) {
  if ((await run({ action: 'unlock', id: key.id })) === undefined) return;
  state.credentials = await api.credentialCount();
  if (state.remotePlace) await reloadRemoteDir();
  else if (state.remoteMode) await reloadRemote();
  else await reload();
  setNotice(i18n.t('file_keys.loaded_notice', { name: key.name }));
}

async function copy(key: FileKeyInfo) {
  try {
    await navigator.clipboard.writeText(key.public_key);
    setNotice(i18n.t('file_keys.copied'));
  } catch {
    error.value = i18n.t('file_keys.copy_failed');
  }
}

async function backup(key: FileKeyInfo) {
  const path = await api.fileKeyPickBackup(true, i18n.t('file_keys.export'));
  if (!path) return;
  let password = await askPassword({ title: i18n.t('file_keys.backup_password'), message: i18n.t('file_keys.backup_hint') });
  if (!password) return;
  let again = await askPassword({ title: i18n.t('encrypt.password_again') });
  if (password !== again) { password = ''; again = ''; error.value = i18n.t('encrypt.password_mismatch'); return; }
  const ok = (await run({ action: 'export_private', id: key.id, path, password })) !== undefined;
  password = ''; again = '';
  if (ok) {
    if (justCreated.value?.id === key.id) justCreated.value = null;
    setNotice(i18n.t('file_keys.backup_done'));
  }
}

async function importBackup() {
  const path = await api.fileKeyPickBackup(false, i18n.t('file_keys.import_private'));
  if (!path) return;
  const name = await askText({ title: i18n.t('file_keys.import_private'), message: i18n.t('file_keys.create_hint'), placeholder: i18n.t('file_keys.name_placeholder') });
  if (!name) return;
  let password = await askPassword({ title: i18n.t('file_keys.backup_password') });
  if (!password) return;
  await run({ action: 'import_private', name, path, password });
  password = '';
}

async function remove(key: FileKeyInfo) {
  const message = `${i18n.t(key.has_private_key ? 'file_keys.remove_private_hint' : 'file_keys.remove_hint')} ${i18n.t('file_keys.remove_locks')}`;
  if (!(await askConfirm({ title: i18n.t('file_keys.remove_title', { name: key.name }), message, danger: true, confirmLabel: i18n.t('file_keys.remove') }))) return;
  // 后端删除会锁定整个会话（含已输入的密码）。先走前端的完整锁定，把列表里已解密的
  // 名字、打开的预览一并清掉；只靠后端的话界面还显示着已解锁的内容
  await lock();
  if ((await run({ action: 'remove', id: key.id })) === undefined) return;
  state.credentials = await api.credentialCount();
  if (justCreated.value?.id === key.id) justCreated.value = null;
}
</script>

<template>
  <div class="overlay dlg-overlay fk-overlay" @click.self="emit('close')">
    <div class="dlg fk-dlg" data-fk="dialog" @keydown.esc="emit('close')">
      <h3><AppIcon name="key" /> {{ i18n.t('file_keys.title') }}</h3>
      <p class="fhint fk-intro">{{ i18n.t('file_keys.explain') }}</p>

      <div v-if="justCreated" class="fk-created" role="status" data-fk="created">
        <span>{{ i18n.t('file_keys.created_backup', { name: justCreated.name }) }}</span>
        <button type="button" class="btn small primary" :disabled="busy" @click="backup(justCreated)">{{ i18n.t('file_keys.backup_now') }}</button>
      </div>

      <section class="fk-sec">
        <div class="fk-head">
          <h4>{{ i18n.t('file_keys.mine') }}</h4>
          <button type="button" class="btn small" data-fk="import-backup" :disabled="busy" @click="importBackup">{{ i18n.t('file_keys.import_private') }}</button>
          <button type="button" class="btn small primary" data-fk="generate" :disabled="busy" @click="create">{{ i18n.t('file_keys.create') }}</button>
        </div>
        <p v-if="!mine.length" class="fk-empty">{{ i18n.t('file_keys.mine_empty') }}</p>
        <ul v-else class="fk-list">
          <li v-for="key in mine" :key="key.id" class="fk-row" data-fk="mine-row">
            <AppIcon name="user" :size="16" class="fk-ico" />
            <div class="fk-nm">
              <div class="fk-name">{{ key.name }}</div>
              <div class="fk-fp">{{ i18n.t('file_keys.fingerprint') }} {{ shortFingerprint(key.id) }}</div>
            </div>
            <span class="tag" :class="key.unlocked ? 'ok' : ''">{{ i18n.t(key.unlocked ? 'file_keys.unlocked' : 'file_keys.locked') }}</span>
            <div class="fk-acts">
              <button v-if="!key.unlocked" type="button" class="btn small" data-fk="unlock" :disabled="busy" :title="i18n.t('file_keys.unlock_hint')" @click="load(key)">{{ i18n.t('file_keys.unlock') }}</button>
              <button type="button" class="btn small" data-fk="copy" @click="copy(key)">{{ i18n.t('file_keys.copy_public') }}</button>
              <button type="button" class="iconbtn" data-fk="export" :disabled="busy" :title="i18n.t('file_keys.export')" :aria-label="i18n.t('file_keys.export')" @click="backup(key)"><AppIcon name="download" :size="16" /></button>
              <button type="button" class="iconbtn danger" data-fk="remove" :disabled="busy" :title="i18n.t('file_keys.remove')" :aria-label="i18n.t('file_keys.remove')" @click="remove(key)"><AppIcon name="trash" :size="16" /></button>
            </div>
          </li>
        </ul>
      </section>

      <section class="fk-sec">
        <div class="fk-head">
          <h4>{{ i18n.t('file_keys.publics') }}</h4>
          <button type="button" class="btn small" data-fk="add-public" :disabled="busy" @click="adding = true">{{ i18n.t('file_keys.add_public') }}</button>
        </div>
        <p v-if="!others.length" class="fk-empty">{{ i18n.t('file_keys.publics_empty') }}</p>
        <ul v-else class="fk-list">
          <li v-for="key in others" :key="key.id" class="fk-row" data-fk="public-row">
            <AppIcon name="key" :size="16" class="fk-ico" />
            <div class="fk-nm">
              <div class="fk-name">{{ key.name }}</div>
              <div class="fk-fp">{{ i18n.t('file_keys.fingerprint') }} {{ shortFingerprint(key.id) }}</div>
            </div>
            <div class="fk-acts">
              <button type="button" class="btn small" data-fk="copy" @click="copy(key)">{{ i18n.t('file_keys.copy_public') }}</button>
              <button type="button" class="iconbtn danger" data-fk="remove" :disabled="busy" :title="i18n.t('file_keys.remove')" :aria-label="i18n.t('file_keys.remove')" @click="remove(key)"><AppIcon name="trash" :size="16" /></button>
            </div>
          </li>
        </ul>
      </section>

      <p class="fhint">{{ i18n.t('file_keys.local_protection') }}</p>
      <div v-if="error" class="errbox" role="alert">{{ error }}</div>
      <div class="acts">
        <button type="button" class="btn" data-fk="close" @click="emit('close')">{{ i18n.t('actions.close') }}</button>
      </div>
    </div>
    <PublicKeyAddDialog v-if="adding" @saved="adding = false" @cancel="adding = false" />
  </div>
</template>

<style scoped>
/* 叠在设置对话框（50）之上，又要低于确认框（80）：删除、备份密码都从这里问出来 */
.fk-overlay { z-index: 60; }
.fk-dlg { width: min(560px, 100%); max-height: 90dvh; overflow-y: auto; }
.fk-intro { margin-top: 0; }
.fk-created {
  display: flex; align-items: center; justify-content: space-between; gap: 12px;
  margin-top: 12px; padding: 10px 12px; font-size: 12.5px; line-height: 1.5;
  border: 1px solid color-mix(in srgb, var(--warn) 45%, transparent);
  border-radius: var(--r-m); background: color-mix(in srgb, var(--warn) 8%, transparent);
}
.fk-sec { margin-top: 18px; }
.fk-head { display: flex; align-items: center; gap: 8px; margin-bottom: 8px; }
.fk-head h4 { margin: 0 auto 0 0; font-size: 13px; }
.fk-empty { margin: 0; padding: 14px 12px; font-size: 12.5px; color: var(--fg2); border: 1px dashed var(--border); border-radius: var(--r-m); }
.fk-list { list-style: none; margin: 0; padding: 0; border: 1px solid var(--border); border-radius: var(--r-m); }
.fk-row { display: flex; align-items: center; gap: 10px; padding: 8px 10px; }
.fk-row + .fk-row { border-top: 1px solid var(--border); }
.fk-ico { color: var(--fg2); flex: 0 0 auto; }
.fk-nm { flex: 1; min-width: 0; }
.fk-name { font-size: 13px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.fk-fp { font-size: 11px; color: var(--fg2); font-family: var(--mono, ui-monospace, monospace); }
.fk-acts { display: flex; align-items: center; gap: 4px; flex: 0 0 auto; }
.iconbtn.danger:hover:not(:disabled) { color: var(--danger); }
@media (--mobile) {
  .fk-row { flex-wrap: wrap; }
  .fk-acts { width: 100%; justify-content: flex-end; }
  .fk-acts .btn, .fk-acts .iconbtn { min-height: 40px; }
}
</style>
