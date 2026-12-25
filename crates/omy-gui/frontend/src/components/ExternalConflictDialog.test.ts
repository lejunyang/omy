import { flushPromises, mount } from '@vue/test-utils';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const h = vi.hoisted(() => ({ resolve: vi.fn() }));
vi.mock('../api', () => ({
  externalEditResolve: h.resolve,
  errCode: (e: { code: string }) => e.code,
}));

import ExternalConflictDialog from './ExternalConflictDialog.vue';

const items = [
  { id: 'a', name: '报告.docx', place: 'NAS' },
  { id: 'b', name: '表格.xlsx', place: 'NAS' },
];
const show = () => mount(ExternalConflictDialog, { props: { items } });

describe('ExternalConflictDialog', () => {
  // 花括号不能省：返回的函数会被 vitest 当成清理函数再调一次
  beforeEach(() => {
    h.resolve.mockReset();
  });

  it('按钮对应的是它自己那一行的文件', async () => {
    h.resolve.mockResolvedValue({});
    const w = show();
    await w.get('[data-conflict="b"] [data-keep="mine"]').trigger('click');
    await flushPromises();
    // 串了行的话，会把另一个文件的远端内容盖掉
    expect(h.resolve).toHaveBeenCalledWith('b', 'mine');
    expect(w.emitted('resolved')).toEqual([['b']]);
  });

  it('没处理成时留在原地说明原因，不当成已解决', async () => {
    h.resolve.mockRejectedValue({ code: 'locked' });
    const w = show();
    await w.get('[data-conflict="a"] [data-keep="both"]').trigger('click');
    await flushPromises();
    expect(w.emitted('resolved')).toBeUndefined();
    expect(w.get('[role="alert"]').text()).not.toBe('');
  });
});
