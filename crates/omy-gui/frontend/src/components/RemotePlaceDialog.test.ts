/** 编辑 WebDAV 位置：密码怎么传给后端决定了它会不会丢。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';

const h = vi.hoisted(() => ({ form: vi.fn(), edit: vi.fn(), add: vi.fn() }));
vi.mock('../i18n', () => ({ __v_isRef: false, t: (k: string) => k, te: (c: string, f: string) => c || f }));
vi.mock('../api', () => ({
  remotePlaceForm: h.form,
  remotePlaceEdit: h.edit,
  remotePlaceAdd: h.add,
  errCode: (e: { code?: string }) => e?.code,
}));

import RemotePlaceDialog from './RemotePlaceDialog.vue';

const saved = {
  name: 'NAS',
  url: 'https://dav.example.com/',
  username: 'me',
  vendor: 'generic',
  writable: true,
  has_password: true,
  password_unopened: false,
};

async function editing() {
  const w = mount(RemotePlaceDialog, { props: { placeId: 'p1' } });
  await flushPromises();
  return w;
}
const save = async (w: Awaited<ReturnType<typeof editing>>) => {
  await w.find('[data-rf="submit"]').trigger('click');
  await flushPromises();
  return h.edit.mock.lastCall?.[0];
};

beforeEach(() => {
  h.form.mockReset().mockResolvedValue(saved);
  h.edit.mockReset().mockResolvedValue(undefined);
});

describe('编辑 WebDAV 位置', () => {
  it('没动密码时告诉后端沿用原来的', async () => {
    const w = await editing();
    await w.find('[data-rf="name"]').setValue('家里');
    // 不这样会怎样：密码框是空的，传成空串后端就当成「不要密码」，改个名字密码就没了。
    expect(await save(w)).toMatchObject({ id: 'p1', name: '家里', password: null });
    expect(w.emitted('edited')).toHaveLength(1);
  });

  it('能换成新密码，也能明确去掉密码', async () => {
    const w = await editing();
    await w.find('[data-rf="password"]').setValue('new');
    expect(await save(w)).toMatchObject({ password: 'new' });
    const other = await editing();
    await other.find('[data-rf="drop-password"]').setValue(true);
    expect(await save(other)).toMatchObject({ password: '' });
  });

  it('保存失败时留在编辑框里并说明原因', async () => {
    h.edit.mockRejectedValue({ code: 'remote_password_needed' });
    const w = await editing();
    await save(w);
    expect(w.find('.err').text()).toBe('remote_password_needed');
    expect(w.emitted('edited')).toBeUndefined();
    h.edit.mockRejectedValue({ code: 'remote_unauthorized' });
    await save(w);
    // 不这样会怎样：密码打错却提示「登录已失效，请重新连接」，没有地方可以重连
    expect(w.find('.err').text()).toBe('rplace.bad_login');
  });
});
