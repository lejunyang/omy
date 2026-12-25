import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), manage: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, fileKeyManage: h.manage, errCode: (e: { code: string }) => e?.code }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, te: (key: string) => key }));
import PublicKeyPicker from './PublicKeyPicker.vue';
import { fileKeys } from '../file-keys';

const pk = (i: number) => `omy-public-v1:${String(i).padStart(48, 'A')}`;
const saved = (i: number) => ({ id: `${i}`.padStart(32, 'f'), name: `钥匙${i}`, public_key: pk(i), has_private_key: false, unlocked: false });

beforeEach(() => {
  fileKeys.value = [saved(1), saved(2)];
  h.list.mockReset().mockResolvedValue(fileKeys.value);
  h.manage.mockReset();
});
function picker(value: string[]) {
  return mount(PublicKeyPicker, { attachTo: document.body, props: { modelValue: value }, global: { stubs: { AppIcon: true } } });
}
describe('PublicKeyPicker', () => {
  it('文件上有、本机没保存的公钥照样显示，移除只去掉那一个', async () => {
    const external = 'omy-public-v1:' + 'Z'.repeat(48);
    const w = picker([pk(1), external]);
    const chips = w.findAll('[data-fk="chip"]');
    expect(chips.length).toBe(2); // 否则保存时会把未保存的外部公钥无声删掉。
    expect(chips[1].text()).toContain('file_keys.unsaved');
    await chips[0].find('[data-fk="chip-remove"]').trigger('click');
    expect(w.emitted('update:modelValue')?.[0]?.[0]).toEqual([external]); // 移除不能连带别的公钥。
    w.unmount();
  });
  it('满 8 个后不能再添加，不会静默截断', async () => {
    const w = picker(Array.from({ length: 8 }, (_, i) => pk(i + 10)));
    expect(w.find('[data-fk="picker-add"]').attributes('disabled')).toBeDefined(); // 格式只有 8 个槽，第 9 个必然失败。
    w.unmount();
  });
  it('在选择器里新加的公钥保存后自动选中', async () => {
    const created = saved(3);
    h.manage.mockResolvedValue(created);
    h.list.mockResolvedValue([saved(1), saved(2), created]);
    const w = picker([]);
    await w.find('[data-fk="picker-add"]').trigger('click'); await flushPromises();
    (document.querySelector('[data-fk="picker-new"]') as HTMLElement).click(); await flushPromises();
    await w.find('[data-fk="name"]').setValue('钥匙3');
    await w.find('[data-fk="public"]').setValue(pk(3));
    await w.find('[data-fk="add-dialog"]').trigger('submit'); await flushPromises();
    expect(h.manage).toHaveBeenCalledWith({ action: 'import_public', name: '钥匙3', public_key: pk(3) });
    expect(w.emitted('update:modelValue')?.at(-1)?.[0]).toEqual([pk(3)]); // 否则加完还得再去下拉里找一遍。
    expect(fileKeys.value.length).toBe(3); // 共享清单要刷新，别处的选择器也能看到。
    w.unmount();
  });
  it('格式不对的公钥即时提示且不能保存', async () => {
    const w = picker([]);
    await w.find('[data-fk="picker-add"]').trigger('click'); await flushPromises();
    (document.querySelector('[data-fk="picker-new"]') as HTMLElement).click(); await flushPromises();
    await w.find('[data-fk="name"]').setValue('x');
    await w.find('[data-fk="public"]').setValue('omy-private-v1:' + 'A'.repeat(48));
    expect(w.find('[data-fk="invalid"]').exists()).toBe(true); // 误贴私钥必须当场指出，而不是保存后报含糊错误。
    expect(w.find('[data-fk="save"]').attributes('disabled')).toBeDefined();
    w.unmount();
  });
});
