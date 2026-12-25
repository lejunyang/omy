<script setup lang="ts">
/** 外部编辑的冲突：远端已被别处修改，本机也改过，让用户决定保留哪一份。
 *
 * 不替用户选：两边都是真实的修改，自动挑一份就是丢掉另一份。关掉对话框也不会
 * 丢东西，本机的修改一直留着，下次回到应用会再问。
 */
import { onBeforeUnmount, ref } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import { registerMobileBack } from '../mobile-platform';
import type { ExternalConflict, ExternalKeep } from '../types';

const props = defineProps<{ items: ExternalConflict[] }>();
const emit = defineEmits<{ close: []; resolved: [id: string] }>();

const busy = ref('');
const error = ref('');
const CHOICES: ExternalKeep[] = ['both', 'mine', 'remote'];

async function choose(item: ExternalConflict, keep: ExternalKeep) {
  if (busy.value) return;
  busy.value = item.id;
  error.value = '';
  try {
    await api.externalEditResolve(item.id, keep);
    emit('resolved', item.id);
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('xconflict.failed'));
  } finally {
    busy.value = '';
  }
}

function close() {
  if (!busy.value) emit('close');
}

onBeforeUnmount(registerMobileBack(() => {
  close();
  return true;
}));
</script>

<template>
  <div class="overlay dlg-overlay" @click.self="close">
    <div class="dlg" role="dialog" :aria-label="i18n.t('xconflict.title')">
      <h3>{{ i18n.t('xconflict.title') }}</h3>
      <p class="hint">{{ i18n.t('xconflict.hint') }}</p>
      <div v-for="item in props.items" :key="item.id" class="xconf" :data-conflict="item.id">
        <div class="xconf-name">{{ item.name }}</div>
        <div v-if="item.place" class="hint">{{ item.place }}</div>
        <div class="xconf-acts">
          <button
            v-for="keep in CHOICES"
            :key="keep"
            type="button"
            class="btn small"
            :class="{ danger: keep === 'remote' }"
            :data-keep="keep"
            :disabled="!!busy"
            :title="i18n.t(`xconflict.${keep}_hint`)"
            @click="choose(item, keep)"
          >
            {{ i18n.t(`xconflict.${keep}`) }}
          </button>
        </div>
      </div>
      <div v-if="error" class="errbox" role="alert">{{ error }}</div>
      <div class="acts">
        <button type="button" class="btn" :disabled="!!busy" @click="close">
          {{ i18n.t('xconflict.later') }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.xconf {
  padding: 10px 0;
  border-top: 1px solid var(--border);
}
.xconf-name {
  overflow-wrap: anywhere;
}
.xconf-acts {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 8px;
}
</style>
