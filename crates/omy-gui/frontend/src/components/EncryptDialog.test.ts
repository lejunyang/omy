import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), config: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, configGet: h.config }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, te: (key: string) => key, tn: (key: string) => key, formatSize: (n: number) => String(n) }));
import EncryptDialog from './EncryptDialog.vue';

beforeEach(() => {
  h.list.mockReset().mockResolvedValue([{ id: 'abcdef0123456789', name: '测试公钥', public_key: 'public-text', has_private_key: false, unlocked: false }]);
  h.config.mockReset().mockResolvedValue({ defaults: { original_action: 'delete' } });
});
function dialog() { return mount(EncryptDialog, { attachTo: document.body, props: { targets: [{ path: '/plain.txt', name: 'plain.txt', size: 10 }] }, global: { stubs: { AppIcon: true, VideoDialog: true } } }); }
/** 选择器的下拉 Teleport 到 body，wrapper.find 找不到，只能从 document 取 */
async function pickFirstKey(wrapper: ReturnType<typeof dialog>) {
  await wrapper.find('[data-fk="picker-add"]').trigger('click'); await flushPromises();
  (document.querySelector('[data-fk="picker-option"]') as HTMLElement).click(); await flushPromises();
}
describe('EncryptDialog 公钥访问', () => {
  it('仅公钥无需私钥或密码，保留原件并禁用删除选项', async () => {
    const wrapper = dialog(); await flushPromises();
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(true); // 否则无任何入口也能加密。
    await pickFirstKey(wrapper);
    expect(wrapper.findAll('[data-fk="chip"]').length).toBe(1); // 选中后要以标签显示，否则用户不知道选了谁。
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(false); // 加密端不应被强制要求持私钥。
    expect((wrapper.find('input[value="delete"]').element as HTMLInputElement).disabled).toBe(true); // 否则会毁掉唯一明文。
    await wrapper.find('form').trigger('submit');
    const request = wrapper.emitted('submit')?.[0]?.[0] as { password: string; public_keys: string[]; original: string };
    expect(request).toMatchObject({ password: '', public_keys: ['public-text'], original: 'keep' });
    wrapper.unmount();
  });
  it('已选的公钥不再出现在候选里，不会重复占入口', async () => {
    const wrapper = dialog(); await flushPromises();
    await pickFirstKey(wrapper);
    await wrapper.find('[data-fk="picker-add"]').trigger('click'); await flushPromises();
    expect(document.querySelector('[data-fk="picker-option"]')).toBeNull(); // 否则同一公钥能被加两次。
    wrapper.unmount();
  });
  it('公钥不会绕过已经填写的密码确认错误', async () => {
    const wrapper = dialog(); await flushPromises();
    await pickFirstKey(wrapper);
    await wrapper.find('#e-pass2').setValue('typo');
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(true); // 否则密码误填被公钥分支吞掉。
    wrapper.unmount();
  });
});
