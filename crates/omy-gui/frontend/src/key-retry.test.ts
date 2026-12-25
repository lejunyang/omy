/** 文件夹改密码部分失败后的重试。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const h = vi.hoisted(() => ({ manageKey: vi.fn(), retryKeyFiles: vi.fn() }));

vi.mock('./api', () => ({
  manageKey: h.manageKey,
  retryKeyFiles: h.retryKeyFiles,
  credentialCount: vi.fn(async () => 1),
  errCode: (e: { code: string }) => e.code,
  uiLog: vi.fn(),
}));
vi.mock('./store/local', () => ({
  encryptable: { value: [] },
  restorable: { value: [] },
  reload: vi.fn(async () => {}),
}));

import { manageKey, retryKeyFiles } from './store/crypto-ops';
import { state } from './store/state';

beforeEach(() => {
  vi.clearAllMocks();
  state.retry = null;
});

describe('retryKeyFiles', () => {
  /** 不这样会怎样：添加与修改给的参数一样，后端分不出来就按「修改」处理，
   *  补上的那几个文件里当前密码被作废，其余文件里却还在。 */
  it('重试时带上原来的操作', async () => {
    h.manageKey.mockRejectedValue({
      code: 'tree_partial',
      params: { files: ['a: busy'], paths: ['/d/a.omy'] },
    });
    h.retryKeyFiles.mockResolvedValue({ files_changed: 1 });
    await manageKey({ path: '/d', action: 'add', current: 'old', next: 'new' });
    await retryKeyFiles();
    expect(h.retryKeyFiles).toHaveBeenCalledWith(
      expect.objectContaining({ action: 'add', current: 'old', next: 'new', paths: ['/d/a.omy'] }),
    );
  });

  /** 不这样会怎样：删除密码失败后出现「只重试这些文件」，点了走的是改密码的
   *  路径，什么也没撤销却提示已补上。 */
  it('删除密码的部分失败不给这种重试', async () => {
    h.manageKey.mockRejectedValue({ code: 'tree_remove_partial', params: { files: ['a: busy'] } });
    await manageKey({ path: '/d', action: 'remove', current: 'old', next: '', slot_index: 1 });
    expect(state.retry).toBeNull();
    expect(state.errorDetails).toEqual(['a: busy']);
  });
});
