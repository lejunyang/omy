import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), manage: vi.fn(), count: vi.fn(), scan: vi.fn(), lock: vi.fn(), reload: vi.fn(), text: vi.fn(), confirm: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, fileKeyManage: h.manage, credentialCount: h.count, scanDirectory: h.scan, errCode: (e: { code: string }) => e?.code }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, te: (key: string) => key }));
vi.mock('../store', () => ({ state: { cwd: '/test', remotePlace: null, remoteMode: false, credentials: 0 }, reload: h.reload, reloadRemoteDir: vi.fn(), reloadRemote: vi.fn(), setNotice: vi.fn(), lock: h.lock }));
vi.mock('../ask', () => ({ askConfirm: h.confirm, askPassword: vi.fn(), askText: h.text }));
import FileKeysDialog from './FileKeysDialog.vue';
const key = { id: 'abcdef0123456789abcdef0123456789', name: '本机', public_key: 'public-text', has_private_key: true, unlocked: false };
beforeEach(() => {
  h.list.mockReset().mockResolvedValue([key]); h.manage.mockReset().mockResolvedValue(null);
  h.count.mockReset().mockResolvedValue(1); h.scan.mockReset().mockResolvedValue([]);
  h.lock.mockReset().mockResolvedValue(undefined); h.reload.mockReset().mockResolvedValue(undefined);
  h.text.mockReset(); h.confirm.mockReset().mockResolvedValue(true);
});
function dialog() { return mount(FileKeysDialog, { global: { stubs: { AppIcon: true } } }); }
describe('FileKeysDialog', () => {
  it('装载只传条目标识，只刷新当前目录，不递归扫描', async () => {
    const wrapper = dialog(); await flushPromises();
    await wrapper.find('[data-fk="unlock"]').trigger('click'); await flushPromises();
    expect(h.manage.mock.calls[0][0]).toMatchObject({ action: 'unlock', id: key.id }); // 否则需要前端持私钥正文。
    expect(h.manage.mock.calls[0][0]).not.toHaveProperty('private_key');
    expect(h.reload).toHaveBeenCalled(); // 不刷新会导致已装入私钥仍显示锁定。
    expect(h.scan).not.toHaveBeenCalled(); // 递归扫描会长时间占住会话锁，期间打开任何目录都卡住。
    wrapper.unmount();
  });
  it('密钥对与他人公钥分组显示，公钥条目没有私钥操作', async () => {
    h.list.mockResolvedValue([key, { ...key, id: 'ffff', name: '同事', has_private_key: false }]);
    const wrapper = dialog(); await flushPromises();
    expect(wrapper.findAll('[data-fk="mine-row"]').length).toBe(1);
    const pub = wrapper.find('[data-fk="public-row"]');
    expect(pub.text()).toContain('同事');
    expect(pub.find('[data-fk="unlock"]').exists()).toBe(false); // 公钥不能用于解密。
    expect(pub.find('[data-fk="export"]').exists()).toBe(false);
    expect(wrapper.text()).not.toContain('public-text'); // 整串公钥不该铺在界面上，只显示指纹。
    expect(wrapper.text()).toContain('ABCD EF01'); // 指纹要能肉眼核对。
    wrapper.unmount();
  });
  it('创建后立即提示备份私钥', async () => {
    h.list.mockResolvedValue([]);
    h.text.mockResolvedValue('笔记本');
    h.manage.mockResolvedValue(key);
    const wrapper = dialog(); await flushPromises();
    expect(wrapper.text()).toContain('file_keys.mine_empty'); // 空状态要说明能做什么，而不是一片空白。
    await wrapper.find('[data-fk="generate"]').trigger('click'); await flushPromises();
    expect(h.manage.mock.calls[0][0]).toMatchObject({ action: 'generate', name: '笔记本' });
    expect(wrapper.find('[data-fk="created"]').exists()).toBe(true); // 私钥只在本机，不提醒备份就是潜在的永久丢失。
    wrapper.unmount();
  });
  it('删除先走前端完整锁定，再删条目', async () => {
    const wrapper = dialog(); await flushPromises();
    await wrapper.find('[data-fk="remove"]').trigger('click'); await flushPromises();
    expect(h.confirm).toHaveBeenCalledOnce();
    expect(h.lock).toHaveBeenCalledOnce(); // 后端删除会锁整个会话，前端不同步清理会继续显示已解密内容。
    expect(h.lock.mock.invocationCallOrder[0]).toBeLessThan(h.manage.mock.invocationCallOrder[0]);
    expect(h.manage.mock.calls[0][0]).toMatchObject({ action: 'remove', id: key.id });
    wrapper.unmount();
  });
});
