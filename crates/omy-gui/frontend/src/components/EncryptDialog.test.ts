import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), config: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, configGet: h.config }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, tn: (key: string) => key, formatSize: (n: number) => String(n) }));
import EncryptDialog from './EncryptDialog.vue';

beforeEach(() => {
  h.list.mockReset().mockResolvedValue([{ id: 'key', name: '测试公钥', public_key: 'public-text', has_private_key: false, unlocked: false }]);
  h.config.mockReset().mockResolvedValue({ defaults: { original_action: 'delete' } });
});
function dialog() { return mount(EncryptDialog, { props: { targets: [{ path: '/plain.txt', name: 'plain.txt', size: 10 }] }, global: { stubs: { AppIcon: true, VideoDialog: true } } }); }
describe('EncryptDialog 公钥访问', () => {
  it('仅公钥无需私钥或密码，保留原件并禁用删除选项', async () => {
    const wrapper = dialog(); await flushPromises();
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(true); // 否则无任何入口也能加密。
    await wrapper.find('[data-fk="select-public"]').setValue(true);
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(false); // 加密端不应被强制要求持私钥。
    expect((wrapper.find('input[value="delete"]').element as HTMLInputElement).disabled).toBe(true); // 否则会毁掉唯一明文。
    await wrapper.find('form').trigger('submit');
    const request = wrapper.emitted('submit')?.[0]?.[0] as { password: string; public_keys: string[]; original: string };
    expect(request).toMatchObject({ password: '', public_keys: ['public-text'], original: 'keep' });
    wrapper.unmount();
  });
  it('第九个公钥被阻止，重复公开文本不多占入口', async () => {
    const wrapper = dialog(); await flushPromises();
    await wrapper.find('[data-fk="extra-public"]').setValue(Array.from({ length: 9 }, (_, i) => `public-${i}`).join('\n'));
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(true); // 不能静默截断授权集合。
    await wrapper.find('[data-fk="extra-public"]').setValue('same-public\nsame-public');
    await wrapper.find('form').trigger('submit');
    expect((wrapper.emitted('submit')?.[0]?.[0] as { public_keys: string[] }).public_keys).toEqual(['same-public']);
    wrapper.unmount();
  });
  it('公钥不会绕过已经填写的密码确认错误', async () => {
    const wrapper = dialog(); await flushPromises();
    await wrapper.find('[data-fk="select-public"]').setValue(true);
    await wrapper.find('#e-pass2').setValue('typo');
    expect((wrapper.find('button[type="submit"]').element as HTMLButtonElement).disabled).toBe(true); // 否则密码误填被公钥分支吞掉。
    wrapper.unmount();
  });
});
