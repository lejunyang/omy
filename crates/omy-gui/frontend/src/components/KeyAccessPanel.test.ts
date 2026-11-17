import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), access: vi.fn(), confirm: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, fileKeyAccess: h.access, errCode: (e: { code: string }) => e?.code }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, te: (key: string) => key }));
vi.mock('../ask', () => ({ askConfirm: h.confirm }));
import KeyAccessPanel from './KeyAccessPanel.vue';
beforeEach(() => {
  h.list.mockReset().mockResolvedValue([{ id: 'key', name: '本机', public_key: 'saved-public', has_private_key: true, unlocked: true }]);
  h.access.mockReset().mockResolvedValue(['saved-public', 'external-public']);
  h.confirm.mockReset().mockResolvedValue(true);
});
function panel(path: string) { return mount(KeyAccessPanel, { props: { path }, global: { stubs: { AppIcon: true } } }); }
describe('KeyAccessPanel', () => {
  it('打开即读出清单，保留未在本机保存的公钥', async () => {
    const wrapper = panel('/encrypted-tree'); await flushPromises();
    expect(h.access).toHaveBeenCalledWith('/encrypted-tree'); // 不能再要求用户先点「读取」。
    expect(wrapper.findAll('[data-fk="chip"]').length).toBe(2); // 否则保存时会无声删除外部公钥。
    expect(wrapper.find('[data-fk="save-access"]').attributes('disabled')).toBeDefined(); // 没改动不能重写文件头。
    wrapper.unmount();
  });
  it('移除公钥先确认，只发送剩下的公开集合', async () => {
    const wrapper = panel('/encrypted-tree'); await flushPromises();
    await wrapper.findAll('[data-fk="chip-remove"]')[1].trigger('click');
    await wrapper.find('[data-fk="save-access"]').trigger('click'); await flushPromises();
    expect(h.confirm).toHaveBeenCalledOnce(); // 旧副本收不回来，移除前必须说清。
    expect(h.access).toHaveBeenLastCalledWith('/encrypted-tree', true, ['saved-public']);
    wrapper.unmount();
  });
  it('锁定时读不出不显示保存，也不当成错误', async () => {
    h.access.mockRejectedValue({ code: 'locked' });
    const wrapper = panel('/locked.omy'); await flushPromises();
    expect(wrapper.find('[data-fk="save-access"]').exists()).toBe(false); // 否则未解锁就能用空清单覆盖公钥访问。
    expect(wrapper.find('[role="alert"]').exists()).toBe(false); // 没输密码时读不出是正常状态。
    wrapper.unmount();
  });
  it('部分改写失败列出真实路径，不谎称整树未改变', async () => {
    const wrapper = panel('/tree'); await flushPromises();
    await wrapper.findAll('[data-fk="chip-remove"]')[0].trigger('click');
    h.access.mockRejectedValue({ code: 'tree_partial_failure', params: { files: [['/tree/failed.omy', 'io_error']] } });
    await wrapper.find('[data-fk="save-access"]').trigger('click'); await flushPromises();
    expect(wrapper.find('.kap-failed li').text()).toBe('/tree/failed.omy'); // 否则用户不知道哪些对象仍是旧授权。
    expect(wrapper.find('[role="status"]').exists()).toBe(false);
    wrapper.unmount();
  });
});
