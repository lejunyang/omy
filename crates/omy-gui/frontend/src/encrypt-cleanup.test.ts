/** 加密与还原的收尾：漏掉的文件要说出来，转换产生的明文中间文件要清掉。
 *
 * 这两件事出错时界面看起来都是「加密成功」，所以只能靠测试守着。
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount, shallowMount } from '@vue/test-utils';

const h = vi.hoisted(() => ({
  encryptPaths: vi.fn(),
  decryptPaths: vi.fn(),
  convertVideo: vi.fn(),
  discardConverted: vi.fn(async (_token: string | null) => {}),
}));

vi.mock('./api', () => ({
  encryptPaths: h.encryptPaths,
  decryptPaths: h.decryptPaths,
  onDecryptProgress: vi.fn(async () => () => {}),
  convertVideo: h.convertVideo,
  discardConverted: h.discardConverted,
  onEncryptProgress: vi.fn(async () => () => {}),
  credentialCount: vi.fn(async () => 1),
  configGet: vi.fn(async () => ({})),
  videoCapabilities: vi.fn(async () => ({ has_ffmpeg: true, muxers: ['mp4'], video_encoders: [] })),
  videoInfo: vi.fn(async () => ({})),
  errCode: () => 'convert_cancelled',
  uiLog: vi.fn(),
}));
vi.mock('./store', () => ({ plainUrl: () => 'x' }));
// 重载列表与本测试无关，且要一整套浏览命令
vi.mock('./store/local', () => ({
  encryptable: { value: [{ path: '/d/photos' }] },
  restorable: { value: [{ path: '/d/x', entry_id: '', is_encrypted_dir: true }] },
  reload: vi.fn(async () => {}),
}));
vi.mock('./i18n', () => ({
  __v_isRef: false,
  t: (key: string, p?: Record<string, unknown>) => (p ? `${key} ${JSON.stringify(p)}` : key),
  te: (code: string) => `[${code}]`,
  tn: (key: string, n: number, p?: Record<string, unknown>) => `${key} ${n} ${JSON.stringify(p ?? {})}`,
  formatSize: (n: number) => String(n),
}));

import { encryptSelected, restoreSelected } from './store/crypto-ops';
import { state } from './store/state';
import EncryptDialog from './components/EncryptDialog.vue';
import VideoDialog from './components/VideoDialog.vue';

const item = (skipped: { path: string; reason: string }[]) => ({ source: '/d/photos', skipped });
const movie = { path: '/d/a.mov', name: 'a.mov', token: 'src', size: 1 };

beforeEach(() => {
  vi.clearAllMocks();
  state.error = '';
  state.notice = '';
});

describe('没能加密进去的条目', () => {
  /** 不这样会怎样：提示只说「已加密 1 个」，用户自己去删原文件夹，那几个就没了。 */
  it('全部成功但有跳过项时要点名，而且不自动消失', async () => {
    h.encryptPaths.mockResolvedValue({
      items: [item([{ path: 'live.sock', reason: 'not_regular' }])],
      failed: [],
    });
    await encryptSelected({});
    expect(state.error).toContain('live.sock');
    expect(state.error).toContain('[not_regular]');
    expect(state.notice).toBe('');
  });

  /** 不这样会怎样：用户知道原文件夹留下了，却不知道是哪个文件的缘故。 */
  it('原件因此保留时，原因与名单都要在', async () => {
    h.encryptPaths.mockResolvedValue({
      items: [item([{ path: 'live.sock', reason: 'not_regular' }])],
      failed: [['/d/photos', 'original_kept_incomplete']],
    });
    await encryptSelected({});
    expect(state.error).toContain('[original_kept_incomplete]');
    expect(state.error).toContain('live.sock');
  });

  /** 不这样会怎样：正常加密也被显示成出错。 */
  it('没有跳过项时照常提示成功', async () => {
    h.encryptPaths.mockResolvedValue({ items: [item([])], failed: [] });
    await encryptSelected({});
    expect(state.error).toBe('');
    expect(state.notice).toContain('notice.encrypted');
  });
});

describe('没能还原出来的条目', () => {
  /** 不这样会怎样：界面说「已还原」，用户接着把密文删了，坏掉的那个文件再也没有机会抢救。 */
  it('要点名，而且不自动消失', async () => {
    h.decryptPaths.mockResolvedValue({
      items: [{ output: '/d/photos', skipped: [['a.jpg', 'damaged']] }],
      failed: [],
    });
    await restoreSelected({});
    expect(state.error).toContain('a.jpg');
    expect(state.error).toContain('[damaged]');
    expect(state.notice).toBe('');
  });

  /** 不这样会怎样：按原名找不到文件，以为少还原了。 */
  it('被改名的要说出来', async () => {
    h.decryptPaths.mockResolvedValue({ items: [{ output: '/d/photos', adjusted: ['a:b.txt'] }], failed: [] });
    await restoreSelected({});
    expect(state.error).toBe('');
    expect(state.notice).toContain('a:b.txt');
  });
});

describe('视频转换的中间文件', () => {
  const openVideo = async () => {
    const w = mount(VideoDialog, {
      props: { entry: movie },
      global: { stubs: { AppIcon: true } },
    });
    await flushPromises();
    await w.find('input[value="remux"]').setValue();
    return w;
  };

  /** 不这样会怎样：安卓返回键直接卸载对话框，转换在后台写完一份没人删的明文。 */
  it('转换途中对话框被卸载：中止转换，迟到的产物也要丢弃', async () => {
    let finish: (v: unknown) => void = () => {};
    h.convertVideo.mockReturnValue(new Promise((r) => { finish = r; }));
    const w = await openVideo();
    await w.find('.vdlg-foot .btn.primary').trigger('click');
    w.unmount();
    expect(h.discardConverted).toHaveBeenCalledWith(null);
    finish({ path: '/d/.omytmp-a.mp4', token: 'tmp' });
    await flushPromises();
    expect(h.discardConverted).toHaveBeenCalledWith('tmp');
  });

  /** 不这样会怎样：转换中误点遮罩，对话框关了而转换还在继续。 */
  it('转换途中点遮罩不关闭', async () => {
    h.convertVideo.mockReturnValue(new Promise(() => {}));
    const w = await openVideo();
    await w.find('.vdlg-foot .btn.primary').trigger('click');
    await w.find('.dlg-overlay').trigger('click');
    expect(w.emitted('cancel')).toBeUndefined();
    w.unmount();
  });

  /** 不这样会怎样：产物刚交给加密对话框就被删，随后加密的其实是未转换的原片。 */
  it('应用之后不删，交给加密对话框', async () => {
    h.convertVideo.mockResolvedValue({ path: '/d/.omytmp-a.mp4', token: 'tmp', size: 1 });
    const w = await openVideo();
    await w.find('.vdlg-foot .btn.primary').trigger('click');
    await flushPromises();
    await w.find('.vdlg-foot .btn.primary').trigger('click');
    expect(w.emitted('apply')?.[0]?.[0]).toMatchObject({ convertedToken: 'tmp' });
    w.unmount();
    expect(h.discardConverted).not.toHaveBeenCalled();
  });

  const openEncrypt = async (busy: boolean) => {
    const w = shallowMount(EncryptDialog, { props: { targets: [movie], busy } });
    await flushPromises();
    const vm = w.vm as unknown as { onVideoApply: (r: unknown) => void };
    vm.onVideoApply({ frame: null, convertedPath: '/d/.omytmp-1.mp4', convertedToken: 't1' });
    return { w, vm };
  };

  /** 不这样会怎样：在加密对话框点取消，明文中间文件留在原目录。 */
  it('放弃加密时丢弃，重新处理时丢弃上一次的', async () => {
    const { w, vm } = await openEncrypt(false);
    vm.onVideoApply({ frame: null, convertedPath: '/d/.omytmp-2.mp4', convertedToken: 't2' });
    expect(h.discardConverted.mock.calls).toEqual([['t1']]);
    w.unmount();
    expect(h.discardConverted.mock.calls).toEqual([['t1'], ['t2']]);
  });

  /** 不这样会怎样：正在读的输入被删，加密或删原件前的核对会失败。 */
  it('正在加密时关闭对话框不删，留给后端', async () => {
    const { w } = await openEncrypt(true);
    w.unmount();
    expect(h.discardConverted).not.toHaveBeenCalled();
  });
});
