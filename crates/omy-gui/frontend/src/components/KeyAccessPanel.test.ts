import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ list: vi.fn(), access: vi.fn() }));
vi.mock('../api', () => ({ fileKeyList: h.list, fileKeyAccess: h.access, errCode: (e: { code: string }) => e?.code }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (key: string) => key, te: (key: string) => key }));
vi.mock('../ask', () => ({ askConfirm: vi.fn(async () => true) }));
import KeyAccessPanel from './KeyAccessPanel.vue';
beforeEach(() => { h.list.mockReset().mockResolvedValue([{ id: 'key', name: '本机', public_key: 'saved-public' }]); h.access.mockReset().mockResolvedValue(['saved-public', 'external-public']); });
describe('KeyAccessPanel', () => {
  it('读取保留未在本机保存的公钥，修改只发送公开集合', async () => {
    const wrapper = mount(KeyAccessPanel, { props: { path: '/encrypted-tree' } }); await flushPromises();
    expect((wrapper.find('[data-fk="access-extra"]').element as HTMLTextAreaElement).value).toBe('external-public'); // 否则保存时会无声删除外部公钥。
    await wrapper.find('[data-fk="save-access"]').trigger('click'); await flushPromises();
    expect(h.access).toHaveBeenLastCalledWith('/encrypted-tree', true, ['saved-public', 'external-public']);
    wrapper.unmount();
  });
  it('读取失败禁止保存，不把未知清单当成空清单覆盖', async () => {
    h.access.mockRejectedValue({ code: 'locked' });
    const wrapper = mount(KeyAccessPanel, { props: { path: '/locked.omy' } }); await flushPromises();
    expect(wrapper.find('[data-fk="save-access"]').exists()).toBe(false); // 否则未解锁就能丢失公钥访问。
    expect(wrapper.find('[role="alert"]').text()).toBe('locked');
    wrapper.unmount();
  });
  it('部分改写失败列出真实路径，不谎称整树未改变', async () => {
    const wrapper = mount(KeyAccessPanel, { props: { path: '/tree' } }); await flushPromises();
    h.access.mockRejectedValue({ code: 'tree_partial_failure', params: { files: [['/tree/failed.omy', 'io_error']] } });
    await wrapper.find('[data-fk="save-access"]').trigger('click'); await flushPromises();
    expect(wrapper.find('li').text()).toBe('/tree/failed.omy'); // 否则用户不知道哪些对象仍是旧授权。
    expect(wrapper.find('[role="status"]').exists()).toBe(false);
    wrapper.unmount();
  });
});
