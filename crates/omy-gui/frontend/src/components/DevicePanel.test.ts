/** 配对入口：两台设备第一次见面时，谁都还没开共享。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';

const h = vi.hoisted(() => ({
  discoverDevices: vi.fn(async (_timeout: number): Promise<object[]> => []),
  pairWith: vi.fn(async (_addr: string, _pin: string, _days: number) => ({ phase: 'done', name: '手机' })),
}));

vi.mock('../api', () => ({
  deviceStatus: vi.fn(async () => ({ exists: true, opened: true, paired_count: 0 })),
  pairedDevices: vi.fn(async () => []),
  shareStatus: vi.fn(async () => ({ running: false })),
  pairStatus: vi.fn(async () => ({ phase: 'idle' })),
  discoverDevices: h.discoverDevices,
  pairWith: h.pairWith,
  errCode: () => 'x',
}));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (k: string) => k, te: (k: string) => k, tn: (k: string) => k }));

import DevicePanel from './DevicePanel.vue';

async function open() {
  const w = mount(DevicePanel, { global: { stubs: { AppIcon: true } } });
  await flushPromises();
  return w;
}

beforeEach(() => vi.clearAllMocks());

describe('输入对方的配对码', () => {
  /** 不这样会怎样：对方要先开共享才会被发现，没开就永远看不到输入框。 */
  it('没有发现任何设备也能输入', async () => {
    const w = await open();
    await w.find('.enter-pin').trigger('click');
    await w.find('#pa').setValue(' 192.168.1.5 ');
    await w.find('#pp').setValue('314159');
    await w.find('.pairform').trigger('submit');
    await flushPromises();
    expect(h.pairWith).toHaveBeenCalledWith('192.168.1.5', '314159', 0);
    expect(w.find('.pairform').exists()).toBe(false);
    w.unmount();
  });

  /** 不这样会怎样：预填的是共享服务的端口，照着配对必然连不上。 */
  it('点发现的设备只带出 IP，不带共享端口', async () => {
    for (const [addr, host] of [['192.168.1.9:50123', '192.168.1.9'], ['[fe80::1]:50123', 'fe80::1']]) {
      h.discoverDevices.mockResolvedValue([{ fingerprint: 'f', name: 'n', addr, paired: false, compatible: true }]);
      const w = await open();
      await w.findAll('.sect-h .btn').at(-1)!.trigger('click');
      await flushPromises();
      await w.find('.drow.clickable').trigger('click');
      expect((w.find('#pa').element as HTMLInputElement).value).toBe(host);
      w.unmount();
    }
  });
});
