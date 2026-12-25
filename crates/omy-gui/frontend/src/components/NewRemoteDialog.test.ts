import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';

vi.mock('../i18n', () => ({
  __v_isRef: false,
  t: (key: string) => key,
  te: (code: string, fallback: string) => code || fallback,
}));

const h = vi.hoisted(() => ({ list: vi.fn(), reattach: vi.fn(), erase: vi.fn(), confirm: vi.fn() }));
vi.mock('../api', () => ({
  telegramDetachedList: h.list,
  telegramPlaceReattach: h.reattach,
  telegramPlaceDeleteAccount: h.erase,
  errCode: (e: { code?: string }) => e?.code,
}));
vi.mock('../ask', () => ({ askConfirm: h.confirm }));
beforeEach(() => {
  h.list.mockReset().mockResolvedValue([]);
  h.reattach.mockReset().mockResolvedValue(undefined);
  h.erase.mockReset().mockResolvedValue(undefined);
  h.confirm.mockReset().mockResolvedValue(true);
});

import NewRemoteDialog from './NewRemoteDialog.vue';

describe('NewRemoteDialog', () => {
  it.each(['webdav', 'telegram', 'feishu', 'virtual'] as const)('选择 %s 时上报对应类型', async (kind) => {
    const wrapper = mount(NewRemoteDialog);
    await wrapper.find(`[data-new-remote="${kind}"]`).trigger('click');
    // 不这样会怎样：三张卡片可能被误接到同一个后续流程，用户选 Telegram 却看到 WebDAV 表单。
    expect(wrapper.emitted('pick')).toEqual([[kind]]);
  });

  it('点击取消关闭选择弹窗', async () => {
    const wrapper = mount(NewRemoteDialog);
    await wrapper.find('[data-new-remote="cancel"]').trigger('click');
    // 不这样会怎样：移动端没有其它稳定退出入口，用户会被困在选择层。
    expect(wrapper.emitted('cancel')).toHaveLength(1);
  });

  it('移除过的 Telegram 账号可以加回来，也可以彻底删除', async () => {
    h.list.mockResolvedValue([{ id: 'p3', name: '小号' }]);
    const wrapper = mount(NewRemoteDialog);
    await flushPromises();
    await wrapper.find('[data-detached="p3"] [data-new-remote="reattach"]').trigger('click');
    await flushPromises();
    // 不这样会怎样：移除时说「之后可以直接加回来」，实际没有任何入口。
    expect(h.reattach).toHaveBeenCalledWith('p3');
    expect(wrapper.emitted('reattached')).toEqual([['p3']]);

    h.confirm.mockResolvedValueOnce(false);
    await wrapper.find('[data-detached="p3"] [data-new-remote="erase"]').trigger('click');
    await flushPromises();
    expect(h.erase).not.toHaveBeenCalled(); // 删登录态不可撤销，没确认就不能做
  });

  it('加不回来时说明原因', async () => {
    h.list.mockResolvedValue([{ id: 'p3', name: '小号' }]);
    h.reattach.mockRejectedValue({ code: 'remote_no_such_place' });
    const wrapper = mount(NewRemoteDialog);
    await flushPromises();
    await wrapper.find('[data-new-remote="reattach"]').trigger('click');
    await flushPromises();
    expect(wrapper.find('[role="alert"]').text()).toBe('remote_no_such_place');
    expect(wrapper.emitted('reattached')).toBeUndefined();
  });
});
