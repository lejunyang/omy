/**
 * 锁定后的界面清理。
 *
 * 锁定的保证在后端，但界面上已经渲染出来的解密内容（真名、选择、容器）只有
 * 前端能收。这里钉住两条「失败也要清」的路径：后端 lock 报错、重载列表失败。
 */
import { describe, it, expect, beforeEach, vi } from 'vitest';

vi.mock('./api.js', () => ({
  lock: vi.fn(),
  browseDirectory: vi.fn(),
  probeDisguised: vi.fn(async () => []),
  remotePlaceList: vi.fn(),
  virtualPlaces: vi.fn(),
  deviceStatus: vi.fn(),
  shareStatus: vi.fn(),
  scanDirectory: vi.fn(),
  remoteBrowse: vi.fn(),
  remoteCacheFileStats: vi.fn(async () => []),
  remoteMetaGet: vi.fn(async () => null),
  remoteMetaPut: vi.fn(async () => undefined),
  remoteEffectiveCaps: vi.fn(async () => null),
  remoteDirProtected: vi.fn(async () => false),
  errCode: () => undefined,
  uiLog: vi.fn(),
}));

import * as api from './api';
import { state, lock, applyLockedState, navigate, openRemotePlace } from './store';

function seedUnlocked() {
  Object.assign(state, {
    cwd: '/d',
    credentials: 2,
    container: { entryId: 'e1', name: '相册', items: [], cwd: '' },
    selected: ['/d/a.omy'],
    entries: [
      { path: '/d/a.omy', name: 'a.omy', is_encrypted: true, unlocked: true, real_name: '真名.jpg' },
      { path: '/d/dir', name: 'MFRGG', is_dir: true, is_encrypted_dir: true, unlocked: true, real_name: '私密' },
      { path: '/d/plain.txt', name: 'plain.txt', is_encrypted: false, unlocked: false, real_name: null },
    ],
  });
}

describe('锁定后的界面清理', () => {
  beforeEach(() => {
    vi.mocked(api.remotePlaceList).mockResolvedValue([]);
    vi.mocked(api.virtualPlaces).mockResolvedValue([]);
    vi.mocked(api.deviceStatus).mockResolvedValue({ opened: false });
    vi.mocked(api.shareStatus).mockResolvedValue({ running: false });
    seedUnlocked();
  });

  it('重载列表失败时也不留解密出来的真名', async () => {
    // 不这样会怎样：navigate 失败会保留旧列表，屏幕上继续显示真名
    vi.mocked(api.browseDirectory).mockRejectedValue(new Error('io'));
    await applyLockedState();
    const names = state.entries.map((e) => e.real_name).filter(Boolean);
    expect(names).toEqual([]);
    expect(state.entries.every((e) => !(e.is_encrypted || e.is_encrypted_dir) || !e.unlocked)).toBe(true);
    expect(state.credentials).toBe(0);
    expect(state.container).toBeNull();
    expect(state.selected).toEqual([]);
  });

  it('后端 lock 报错时界面仍然切到锁定态', async () => {
    // 不这样会怎样：lock() 抛出后直接返回，凭据数与真名都留在界面上（fail-open）
    vi.mocked(api.lock).mockRejectedValue(new Error('boom'));
    vi.mocked(api.browseDirectory).mockResolvedValue([]);
    await expect(lock()).rejects.toThrow('boom');
    expect(state.credentials).toBe(0);
    expect(state.container).toBeNull();
  });

  it('锁定前就在跑的扫描，结果晚到也不能把真名贴回来', async () => {
    let finish: (rows: any[]) => void = () => {};
    vi.mocked(api.scanDirectory).mockReturnValue(new Promise((r) => { finish = r; }));
    vi.mocked(api.browseDirectory).mockImplementation(async () => [
      { path: '/d/a.omy', name: 'a.omy', is_encrypted: true, unlocked: false, real_name: null },
    ]);
    const before = navigate('/d');
    await vi.waitFor(() => expect(api.scanDirectory).toHaveBeenCalled());
    await applyLockedState();
    finish([{ path: '/d/a.omy', id: '1', name: '真名.jpg', unlocked: true }]);
    await before;
    // 不这样会怎样：锁定重载的是同一个目录，只比路径的话旧结果会被当成新的
    expect(state.entries.map((e) => e.real_name)).toEqual([null]);
  });

  it('锁定后再点云盘位置，看不到上一次的目录内容；加密位置不留磁盘快照', async () => {
    vi.mocked(api.browseDirectory).mockResolvedValue([]);
    const places = [
      { id: 'secret', kind: 'telegram', tg_encrypted: true },
      { id: 'open', kind: 'telegram', tg_encrypted: false },
    ];
    vi.mocked(api.remotePlaceList).mockResolvedValue(places);
    Object.assign(state, { remotePlaces: places });
    vi.mocked(api.remoteBrowse).mockResolvedValue([
      { id: 'tg:1', name: '家庭群', is_dir: true, is_encrypted: true, unlocked: true, real_name: '真名.jpg' },
    ]);
    await openRemotePlace('secret');
    expect(state.remoteItems).toHaveLength(1);
    expect(api.remoteMetaPut).not.toHaveBeenCalled();
    await openRemotePlace('open');
    const saved = new TextDecoder().decode(vi.mocked(api.remoteMetaPut).mock.calls[0][2] as Uint8Array);
    expect(saved).toContain('家庭群');
    expect(saved).not.toContain('真名');

    await applyLockedState();
    vi.mocked(api.remoteBrowse).mockRejectedValue(new Error('locked'));
    await openRemotePlace('secret');
    // 不这样会怎样：密码框后面照样列着对话名和解密出来的文件名
    expect(state.remoteItems).toEqual([]);
    state.remotePlace = '';
  });

  it('并发触发的两次清理只重载一次列表', async () => {
    // 主动锁定与后端事件几乎同时到达，不合并的话每次锁定都要重载两遍目录
    vi.mocked(api.browseDirectory).mockResolvedValue([]);
    vi.mocked(api.browseDirectory).mockClear();
    await Promise.all([applyLockedState(), applyLockedState()]);
    expect(api.browseDirectory).toHaveBeenCalledTimes(1);
  });
});
