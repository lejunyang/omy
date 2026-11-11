import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), manage: vi.fn(), count: vi.fn(), scan: vi.fn(), lock: vi.fn(), reload: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, fileKeyManage: h.manage, credentialCount: h.count, scanDirectory: h.scan, errCode: (e: { code: string }) => e?.code }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, te: (key: string) => key }));
vi.mock('../store', () => ({ state: { cwd: '/test', remotePlace: null, remoteMode: false, credentials: 0 }, reload: h.reload, reloadRemoteDir: vi.fn(), reloadRemote: vi.fn(), setNotice: vi.fn(), lock: h.lock }));
vi.mock('../ask', () => ({ askConfirm: vi.fn(async () => true), askPassword: vi.fn(), askText: vi.fn() }));
import FileKeysPanel from './FileKeysPanel.vue';
const key = { id: 'key-id', name: '本机', public_key: 'public-text', has_private_key: true, unlocked: false };
beforeEach(() => {
  h.list.mockReset().mockResolvedValue([key]); h.manage.mockReset().mockResolvedValue(null);
  h.count.mockReset().mockResolvedValue(1); h.scan.mockReset().mockResolvedValue([]);
  h.lock.mockReset().mockResolvedValue(undefined); h.reload.mockReset().mockResolvedValue(undefined);
});
describe('FileKeysPanel', () => {
  it('装入只传条目标识，刷新扫描，不输出任何私钥', async () => {
    const wrapper = mount(FileKeysPanel); await flushPromises();
    await wrapper.find('[data-fk="unlock"]').trigger('click'); await flushPromises();
    expect(h.manage.mock.calls[0][0]).toMatchObject({ action: 'unlock', id: 'key-id' }); // 否则需要前端持私钥正文。
    expect(h.manage.mock.calls[0][0]).not.toHaveProperty('private_key');
    expect(h.scan).toHaveBeenCalledWith('/test', true); // 不刷扫描会导致已装入私钥仍显示锁定。
    expect(h.reload).toHaveBeenCalled();
    wrapper.unmount();
  });
  it('锁定走完整会话清理，不能只从列表去掉徽标', async () => {
    h.list.mockResolvedValue([{ ...key, unlocked: true }]);
    const wrapper = mount(FileKeysPanel); await flushPromises();
    await wrapper.find('[data-fk="unlock"]').trigger('click'); await flushPromises();
    expect(h.lock).toHaveBeenCalledOnce(); // 否则打开的预览、远程容器还会留下访问。
    expect(h.lock.mock.invocationCallOrder[0]).toBeLessThan(h.manage.mock.invocationCallOrder[0]);
    wrapper.unmount();
  });
  it('仅公钥条目不显示私钥装入或导出入口', async () => {
    h.list.mockResolvedValue([{ ...key, has_private_key: false }]);
    const wrapper = mount(FileKeysPanel); await flushPromises();
    expect(wrapper.find('[data-fk="unlock"]').exists()).toBe(false); // 公钥不能用于解密。
    expect(wrapper.find('[data-fk="export"]').exists()).toBe(false);
    wrapper.unmount();
  });
});
