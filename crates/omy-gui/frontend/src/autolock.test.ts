/** 自动锁定的计时。 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('./api', () => ({ lock: vi.fn() }));
const hideInRecents = vi.hoisted(() => vi.fn());
vi.mock('./mobile-platform', () => ({ hideInRecents }));

import { configureAutoLock, initAutoLock, markActive, playing } from './autolock';

const lock = vi.fn(async () => {});

describe('自动锁定', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    lock.mockClear();
    playing.value = false;
    initAutoLock(lock);
    configureAutoLock({ auto_lock_secs: 300 });
  });
  afterEach(() => vi.useRealTimers());

  it('睡眠醒来后先点一下，也要锁。不这样会怎样：谁来点一下屏幕都能看到解密的内容', () => {
    // 只拨钟、不推进计时器，等于系统睡眠：时间过去了，计时器一次都没跑
    vi.setSystemTime(Date.now() + 8 * 3600_000);
    markActive();
    expect(lock).toHaveBeenCalledTimes(1);
  });

  it('没到时间时点击只是重新计时', () => {
    vi.advanceTimersByTime(200_000);
    markActive();
    vi.advanceTimersByTime(200_000);
    expect(lock).not.toHaveBeenCalled();
    vi.advanceTimersByTime(101_000);
    expect(lock).toHaveBeenCalledTimes(1);
  });

  it('播放中不锁，否则看片看到一半画面没了', () => {
    playing.value = true;
    vi.advanceTimersByTime(3600_000);
    markActive();
    expect(lock).not.toHaveBeenCalled();
  });

  it('「切后台立即锁定」同时让最近任务里看不到画面', () => {
    configureAutoLock({ auto_lock_secs: 0, lock_on_background: true });
    // 不这样会怎样：系统在切走的瞬间截图，页面还没换成锁定界面，设置里承诺的
    // 「防任务切换器截图」在 Android 上完全不起作用
    expect(hideInRecents).toHaveBeenLastCalledWith(true);
    // 关掉设置要恢复，否则旧版 Android 上会一直不能截屏
    configureAutoLock({ auto_lock_secs: 0, lock_on_background: false });
    expect(hideInRecents).toHaveBeenLastCalledWith(false);
  });
});
