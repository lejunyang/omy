<script setup lang="ts">
/** 统一的新建远程位置入口。
 *
 * 三种位置的后续流程差异很大，所以这里只负责选择类型；选择后关闭本层，
 * 由根组件打开原有 WebDAV / Telegram 流程，或创建虚拟远程。
 */
import { onMounted, ref } from 'vue';
import * as i18n from '../i18n';
import * as api from '../api';
import { askConfirm } from '../ask';
import type { DetachedAccount } from '../types';

const emit = defineEmits<{
  (e: 'pick', kind: 'webdav' | 'telegram' | 'feishu' | 'virtual'): void;
  (e: 'reattached', id: string): void;
  (e: 'cancel'): void;
}>();

/** 从列表移除过、登录态还在本机的账号。移除时说过「可以直接加回来」，入口就在这里。 */
const detached = ref<DetachedAccount[]>([]);
const error = ref('');
async function loadDetached() {
  // 读不到时照常显示四种类型：加新位置不该被它挡住
  detached.value = (await api.telegramDetachedList().catch(() => [])) || [];
}
onMounted(loadDetached);

async function run(step: () => Promise<void>) {
  error.value = '';
  try {
    await step();
  } catch (e) {
    error.value = i18n.te(api.errCode(e), i18n.t('rplace.reattach_failed'));
    await loadDetached();
  }
}
const reattach = (a: DetachedAccount) =>
  run(async () => {
    await api.telegramPlaceReattach(a.id);
    emit('reattached', a.id);
  });
const erase = (a: DetachedAccount) =>
  run(async () => {
    const title = i18n.t('rplace.delete_account_confirm', { name: a.name });
    if (!(await askConfirm({ title, danger: true }))) return;
    await api.telegramPlaceDeleteAccount(a.id);
    await loadDetached();
  });
</script>

<template>
  <!-- 用全局的 .overlay.dlg-overlay / .dlg：与其它对话框同一套外观与动效，
       手机上同样是底部弹层。原来自带一套 .mask / .dlg / .btn 样式，手机上是
       居中弹窗，与别的对话框风格不一致 -->
  <div class="overlay dlg-overlay" @click.self="$emit('cancel')">
    <div class="dlg nr-dlg" data-new-remote="dialog">
      <h3>{{ i18n.t('rplace.new') }}</h3>
      <div class="methods">
        <button class="mcard" data-new-remote="webdav" @click="$emit('pick', 'webdav')">
          <AppIcon class="mi" name="cloud" />
          <b>{{ i18n.t('rplace.new_webdav') }}</b>
          <span class="d">{{ i18n.t('rplace.new_webdav_desc') }}</span>
        </button>
        <button class="mcard" data-new-remote="telegram" @click="$emit('pick', 'telegram')">
          <AppIcon class="mi" name="send" />
          <b>{{ i18n.t('rplace.new_telegram') }}</b>
          <span class="d">{{ i18n.t('rplace.new_telegram_desc') }}</span>
        </button>
        <button class="mcard" data-new-remote="feishu" @click="$emit('pick', 'feishu')">
          <AppIcon class="mi" name="cloud" />
          <b>{{ i18n.t('feishu.title') }}</b>
          <span class="d">{{ i18n.t('feishu.desc') }}</span>
        </button>
        <button class="mcard" data-new-remote="virtual" @click="$emit('pick', 'virtual')">
          <AppIcon class="mi" name="archive" />
          <b>{{ i18n.t('rplace.new_virtual') }}</b>
          <span class="d">{{ i18n.t('rplace.new_virtual_desc') }}</span>
        </button>
      </div>
      <div v-if="detached.length" class="detached">
        <div class="d">{{ i18n.t('rplace.detached_title') }}</div>
        <div v-for="a in detached" :key="a.id" class="drow" :data-detached="a.id">
          <span class="dn">{{ a.name }}</span>
          <button class="btn small" data-new-remote="reattach" @click="reattach(a)">
            {{ i18n.t('rplace.reattach') }}
          </button>
          <button class="btn small danger" data-new-remote="erase" @click="erase(a)">
            {{ i18n.t('rplace.erase_login') }}
          </button>
        </div>
      </div>
      <div v-if="error" class="err" role="alert">{{ error }}</div>
      <div class="acts">
        <button class="btn" data-new-remote="cancel" @click="$emit('cancel')">
          {{ i18n.t('common.cancel') }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.nr-dlg {
  width: min(620px, 100%);
}
.methods {
  display: grid;
  grid-template-columns: repeat(2, 1fr);
  gap: 10px;
  margin: 6px 0 12px;
}
.mcard {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 4px;
  padding: 14px 12px;
  text-align: start;
  color: var(--fg);
  background: var(--bg2);
  border: 1px solid var(--border);
  border-radius: var(--r-m);
  cursor: pointer;
}
.mcard:hover,
.mcard:focus-visible {
  border-color: var(--accent);
}
.mcard .mi { font-size: 22px; }
.mcard b { font-size: 13px; }
.mcard .d {
  font-size: 11.5px;
  line-height: 1.45;
  color: var(--fg2);
}
.detached { margin-bottom: 12px; }
.detached .d { font-size: 12px; color: var(--fg2); margin-bottom: 6px; }
.drow { display: flex; align-items: center; gap: 8px; padding: 4px 0; }
.dn { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.err { color: var(--danger); font-size: 12.5px; margin-bottom: 10px; }
@media (--mobile) {
  .methods { grid-template-columns: 1fr; }
  .btn, .mcard { min-height: 44px; }
}
</style>
