/**
 * 本地目录浏览的竞态：后发先至时，界面必须停在最后一次点击的目录。
 *
 * 不这样会怎样：双击进 A、紧接着点面包屑回 B，A 的读目录晚回来，
 * 界面显示 A 的内容，而用户以为自己在 B——随后的删除、加密都作用在错的目录上。
 */
import { describe, it, expect, vi } from 'vitest';

vi.mock('./api.js', () => ({
  browseDirectory: vi.fn(),
  probeDisguised: vi.fn(async () => []),
  scanDirectory: vi.fn(async () => []),
  configGet: vi.fn(async () => ({ ui: {} })),
  configSet: vi.fn(),
  errCode: () => undefined,
  uiLog: vi.fn(),
}));

import * as api from './api';
import { state, navigate } from './store';

describe('navigate 竞态', () => {
  it('先发的请求后回来时被丢弃', async () => {
    let releaseA: (v: any) => void = () => {};
    vi.mocked(api.browseDirectory).mockImplementation((dir: string) =>
      dir === '/a'
        ? new Promise((r) => { releaseA = r; })
        : Promise.resolve([{ path: '/b/x', name: 'x' }]),
    );
    const a = navigate('/a');
    await navigate('/b');
    releaseA([{ path: '/a/old', name: 'old' }]);
    await a;
    expect(state.cwd).toBe('/b');
    expect(state.entries.map((e) => e.path)).toEqual(['/b/x']);
    expect(state.busy).toBe(false);
  });

  it('列表到了就收起加载态，不等逐个读文件头的扫描', async () => {
    vi.mocked(api.browseDirectory).mockResolvedValue([{ path: '/dl/a.zip', name: 'a.zip' }]);
    let releaseScan: (v: any) => void = () => {};
    vi.mocked(api.scanDirectory).mockImplementation(() => new Promise((r) => { releaseScan = r; }));
    state.credentials = 1;
    const done = navigate('/dl');
    await vi.waitFor(() => expect(api.scanDirectory).toHaveBeenCalled());
    expect(state.busy).toBe(false); // 否则大目录第一次进入时一直转圈，看起来像读不出来。
    expect(state.entries.map((e) => e.path)).toEqual(['/dl/a.zip']);
    releaseScan([]);
    await done;
    state.credentials = 0;
  });

  it('后台补查到的伪装密文改标为加密，并去掉按后缀猜的预览', async () => {
    vi.mocked(api.browseDirectory).mockResolvedValue([
      { path: '/p/photo.jpg', name: 'photo.jpg', is_encrypted: false, preview: 'image', mime: 'image/jpeg' },
      { path: '/p/real.jpg', name: 'real.jpg', is_encrypted: false, preview: 'image', mime: 'image/jpeg' },
    ]);
    vi.mocked(api.probeDisguised).mockResolvedValue(['/p/photo.jpg']);
    await navigate('/p');
    await vi.waitFor(() => expect(state.entries[0].is_encrypted).toBe(true));
    expect(state.entries[0].preview).toBeNull(); // 当图片预览只会显示损坏。
    expect(state.entries[1].is_encrypted).toBe(false); // 不能连带误标普通文件。
  });
});
