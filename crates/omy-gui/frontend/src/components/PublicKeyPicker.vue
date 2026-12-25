<script setup lang="ts">
/** 选择「谁能用私钥打开」：已选的显示成标签，点「添加」从已保存的公钥里挑。
 *
 * 加密对话框与文件密钥对话框共用。以前两处各放一组原生复选框加一个
 * 「每行粘贴一个公钥」的文本框，用户要自己复制粘贴长串公钥、自己数有没有
 * 超过 8 个；现在新公钥走「添加公钥」对话框保存一次，之后都是点选。 */
import { computed, ref } from 'vue';
import * as i18n from '../i18n';
import { usePopover } from '../popover';
import type { FileKeyInfo } from '../types';
import { fileKeys, shortFingerprint, unsavedTail } from '../file-keys';
import PublicKeyAddDialog from './PublicKeyAddDialog.vue';

/** 与 omy-core `MAX_PUBLIC_KEYS` 一致：格式里固定 8 个槽位 */
const MAX = 8;

const props = defineProps<{ modelValue: string[]; disabled?: boolean }>();
const emit = defineEmits<{ 'update:modelValue': [value: string[]] }>();

const trigger = ref<HTMLElement | null>(null);
const panel = ref<HTMLElement | null>(null);
const pop = usePopover(trigger, panel);
const adding = ref(false);

const byKey = computed(() => new Map(fileKeys.value.map((k) => [k.public_key, k])));
const chips = computed(() => props.modelValue.map((pk) => {
  const k = byKey.value.get(pk);
  return { pk, name: k?.name ?? i18n.t('file_keys.unsaved'), fp: k ? shortFingerprint(k.id) : `…${unsavedTail(pk)}`, mine: !!k?.has_private_key };
}));
const choices = computed(() => fileKeys.value.filter((k) => !props.modelValue.includes(k.public_key)));
const full = computed(() => props.modelValue.length >= MAX);

function add(k: FileKeyInfo) {
  if (full.value) return;
  emit('update:modelValue', [...props.modelValue, k.public_key]);
  pop.hide();
}
function remove(pk: string) {
  emit('update:modelValue', props.modelValue.filter((v) => v !== pk));
}
function newKey() {
  pop.hide();
  adding.value = true;
}
function onSaved(k: FileKeyInfo) {
  adding.value = false;
  if (!props.modelValue.includes(k.public_key) && !full.value) emit('update:modelValue', [...props.modelValue, k.public_key]);
}
</script>

<template>
  <div class="pkp" data-fk="picker">
    <span v-for="c in chips" :key="c.pk" class="pkp-chip" data-fk="chip">
      <AppIcon :name="c.mine ? 'user' : 'key'" :size="13" />
      <span class="pkp-name">{{ c.name }}</span>
      <span class="pkp-fp">{{ c.fp }}</span>
      <button type="button" class="pkp-x" data-fk="chip-remove" :disabled="disabled" :aria-label="i18n.t('file_keys.remove_from_list')" @click="remove(c.pk)">
        <AppIcon name="close" :size="12" />
      </button>
    </span>
    <button
      ref="trigger"
      type="button"
      class="pkp-add"
      data-fk="picker-add"
      :disabled="disabled || full"
      aria-haspopup="listbox"
      :aria-expanded="pop.open.value"
      @click="pop.toggle()"
    >
      <AppIcon name="plus" :size="13" /> {{ i18n.t('file_keys.picker_add') }}
    </button>
    <span class="pkp-count" :class="{ full }">{{ modelValue.length }} / {{ MAX }}</span>
    <Teleport to="body">
      <ul
        v-if="pop.open.value"
        ref="panel"
        class="osel-panel pkp-panel"
        :class="{ 'pop-measuring': pop.measuring.value }"
        role="listbox"
        :style="pop.style.value"
      >
        <li v-for="k in choices" :key="k.id" class="osel-opt" role="option" aria-selected="false" data-fk="picker-option" @click="add(k)">
          <span class="pkp-opt"><AppIcon :name="k.has_private_key ? 'user' : 'key'" :size="14" /> {{ k.name }}</span>
          <span class="pkp-fp">{{ shortFingerprint(k.id) }}</span>
        </li>
        <li v-if="!choices.length" class="pkp-none">{{ i18n.t(fileKeys.length ? 'file_keys.picker_all_added' : 'file_keys.picker_none') }}</li>
        <li class="osel-opt pkp-new" role="option" aria-selected="false" data-fk="picker-new" @click="newKey">
          <span class="pkp-opt"><AppIcon name="plus" :size="14" /> {{ i18n.t('file_keys.add_public') }}…</span>
        </li>
      </ul>
    </Teleport>
    <PublicKeyAddDialog v-if="adding" @saved="onSaved" @cancel="adding = false" />
  </div>
</template>

<style scoped>
.pkp { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
.pkp-chip {
  display: inline-flex; align-items: center; gap: 6px;
  max-width: 100%; min-height: 28px; padding: 0 4px 0 10px;
  border: 1px solid var(--border); border-radius: 14px; background: var(--bg3);
  font-size: 12.5px;
}
.pkp-name { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.pkp-fp { font-family: var(--mono, ui-monospace, monospace); font-size: 11px; color: var(--fg2); }
.pkp-x {
  display: inline-flex; align-items: center; justify-content: center;
  width: 20px; height: 20px; border: none; border-radius: 50%;
  background: none; color: var(--fg2); cursor: pointer;
}
.pkp-x:hover:not(:disabled) { background: var(--bg2); color: var(--fg); }
.pkp-add {
  display: inline-flex; align-items: center; gap: 4px;
  min-height: 28px; padding: 0 10px;
  border: 1px dashed var(--border); border-radius: 14px;
  background: none; color: var(--accent); font-size: 12.5px; cursor: pointer;
}
.pkp-add:disabled { color: var(--fg2); cursor: default; opacity: 0.6; }
.pkp-count { margin-inline-start: auto; font-size: 11.5px; color: var(--fg2); }
.pkp-count.full { color: var(--warn); }
.pkp-opt { display: inline-flex; align-items: center; gap: 8px; }
.pkp-none { padding: 8px 10px; font-size: 12px; color: var(--fg2); }
.pkp-new { border-top: 1px solid var(--border); margin-top: 4px; color: var(--accent); }
@media (--mobile) { .pkp-chip, .pkp-add { min-height: 36px; } }
</style>
