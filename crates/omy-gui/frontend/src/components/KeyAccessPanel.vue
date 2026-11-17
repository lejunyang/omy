<script setup lang="ts">
/** 文件 / 加密目录的「谁能用私钥打开」。
 *
 * 打开对话框就自动读出当前清单，不再要用户先点「读取公钥访问」——那个按钮
 * 存在的唯一意义是「读之前界面是空的」，而空界面会被误读成「没人能打开」。 */
import { computed, onMounted, ref } from 'vue';
import * as api from '../api';
import * as i18n from '../i18n';
import { askConfirm } from '../ask';
import { refreshFileKeys } from '../file-keys';
import PublicKeyPicker from './PublicKeyPicker.vue';

const props = defineProps<{ path: string; disabled?: boolean }>();

/** 文件上现有的清单；用来判断有没有改动，没改动就不让保存（保存会重写文件头） */
const original = ref<string[]>([]);
const selected = ref<string[]>([]);
const loaded = ref(false);
const busy = ref(false);
const error = ref('');
const failedPaths = ref<string[]>([]);
const notice = ref('');

const dirty = computed(() => {
  const a = [...original.value].sort();
  const b = [...selected.value].sort();
  return a.length !== b.length || a.some((v, i) => v !== b[i]);
});

async function load() {
  busy.value = true; error.value = ''; notice.value = ''; failedPaths.value = [];
  try {
    const [, current] = await Promise.all([refreshFileKeys(), api.fileKeyAccess(props.path)]);
    original.value = current;
    selected.value = [...current];
    loaded.value = true;
  } catch (e) {
    loaded.value = false;
    // 锁定时读不出是正常的：用户还没输密码，不应显示成红色错误
    error.value = api.errCode(e) === 'locked' ? '' : i18n.te(api.errCode(e));
  } finally { busy.value = false; }
}
onMounted(load);

async function save() {
  if (!loaded.value || busy.value || props.disabled || !dirty.value) return;
  // 移除公钥要先说清：只影响这一份文件，别人手里的旧副本收不回来
  const removing = original.value.some((k) => !selected.value.includes(k));
  if (removing && !(await askConfirm({ title: i18n.t('file_keys.save_access'), message: i18n.t('file_keys.access_hint'), danger: selected.value.length === 0 }))) return;
  busy.value = true; error.value = ''; notice.value = ''; failedPaths.value = [];
  try {
    original.value = await api.fileKeyAccess(props.path, true, selected.value);
    selected.value = [...original.value];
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
  <section v-if="loaded || error" class="field key-access-panel" data-fk="access-panel">
    <div class="flabel">{{ i18n.t('file_keys.who_can_open') }}</div>
    <template v-if="loaded">
      <PublicKeyPicker v-model="selected" :disabled="busy || disabled" />
      <div class="fhint">{{ i18n.t('file_keys.access_desc') }}</div>
      <div class="kap-acts">
        <span v-if="notice" class="kap-ok" role="status">{{ notice }}</span>
        <button type="button" class="btn small" data-fk="save-access" :disabled="busy || disabled || !dirty" @click="save">{{ i18n.t('file_keys.save_access') }}</button>
      </div>
    </template>
    <p v-if="error" class="ferr" role="alert">{{ error }}</p>
    <ul v-if="failedPaths.length" class="kap-failed"><li v-for="path in failedPaths" :key="path">{{ path }}</li></ul>
  </section>
</template>

<style scoped>
.kap-acts { display: flex; align-items: center; justify-content: flex-end; gap: 10px; margin-top: 8px; }
.kap-ok { font-size: 12px; color: var(--ok); }
.kap-failed { margin: 6px 0 0; padding-inline-start: 18px; font-size: 11.5px; color: var(--fg2); overflow-wrap: anywhere; }
</style>
