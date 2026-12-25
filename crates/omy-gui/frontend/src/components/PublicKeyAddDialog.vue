<script setup lang="ts">
/** 保存一把别人给的公钥：起个名字 + 粘贴公钥文本。
 *
 * 单独成对话框而不是在设置页常驻输入框：添加公钥是偶尔才做的事，常驻的
 * 空输入框只会让人以为「必须填点什么」。 */
import { computed, onMounted, ref, useTemplateRef } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import type { FileKeyInfo } from '../types';
import { looksLikePublicKey, refreshFileKeys } from '../file-keys';

const emit = defineEmits<{ (e: 'saved', key: FileKeyInfo): void; (e: 'cancel'): void }>();

const name = ref('');
const text = ref('');
const busy = ref(false);
const error = ref('');
const nameInput = useTemplateRef<HTMLInputElement>('nameInput');

const trimmed = computed(() => text.value.trim());
/** 空的时候不报错，只在用户真的贴了东西且明显不对时才提示 */
const invalid = computed(() => !!trimmed.value && !looksLikePublicKey(trimmed.value));
const canSave = computed(() => !busy.value && !!name.value.trim() && looksLikePublicKey(trimmed.value));

async function paste() {
  try {
    text.value = (await navigator.clipboard.readText()).trim();
  } catch {
    error.value = i18n.t('file_keys.paste_failed');
  }
}

async function save() {
  if (!canSave.value) return;
  busy.value = true;
  error.value = '';
  try {
    const saved = await api.fileKeyManage({ action: 'import_public', name: name.value.trim(), public_key: trimmed.value });
    await refreshFileKeys();
    if (saved) emit('saved', saved);
  } catch (e) {
    error.value = i18n.te(api.errCode(e));
  } finally {
    busy.value = false;
  }
}

onMounted(() => nameInput.value?.focus());
</script>

<template>
  <div class="overlay dlg-overlay pk-add-overlay" @click.self="emit('cancel')">
    <form class="dlg narrow" data-fk="add-dialog" @submit.prevent="save" @keydown.esc.prevent="emit('cancel')">
      <h3><AppIcon name="key" /> {{ i18n.t('file_keys.add_public') }}</h3>
      <p class="fhint">{{ i18n.t('file_keys.add_public_hint') }}</p>
      <div class="field">
        <label class="flabel" for="pk-name">{{ i18n.t('file_keys.name') }}</label>
        <input id="pk-name" ref="nameInput" v-model="name" type="text" data-fk="name" maxlength="128" autocomplete="off" :placeholder="i18n.t('file_keys.name_placeholder')" />
      </div>
      <div class="field">
        <label class="flabel" for="pk-text">{{ i18n.t('file_keys.public_key') }}</label>
        <div class="pk-row">
          <input id="pk-text" v-model="text" type="text" data-fk="public" spellcheck="false" autocomplete="off" placeholder="omy-public-v1:…" />
          <button type="button" class="btn small" data-fk="paste" @click="paste"><AppIcon name="paste" :size="14" /> {{ i18n.t('file_keys.paste') }}</button>
        </div>
        <div v-if="invalid" class="ferr" data-fk="invalid">{{ i18n.t('file_keys.public_invalid') }}</div>
      </div>
      <div v-if="error" class="errbox" role="alert">{{ error }}</div>
      <div class="acts">
        <button type="button" class="btn" :disabled="busy" @click="emit('cancel')">{{ i18n.t('actions.cancel') }}</button>
        <button type="submit" class="btn primary" data-fk="save" :disabled="!canSave">{{ i18n.t('file_keys.save_public') }}</button>
      </div>
    </form>
  </div>
</template>

<style scoped>
/* 会叠在加密对话框（.overlay 为 100）或密钥管理对话框之上打开；低于浮层的 1400，下拉仍能盖住它 */
.pk-add-overlay { z-index: 110; }
.pk-row { display: flex; gap: 8px; }
.pk-row input { flex: 1; min-width: 0; font-family: var(--mono, ui-monospace, monospace); font-size: 12px; }
</style>
