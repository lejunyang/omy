import { afterEach, describe, expect, it, vi } from 'vitest';
import { readHead } from './preview-text';

/** 每次最多给 `step` 字节的后端。 */
function server(data: Uint8Array, step: number) {
  const ranges: string[] = [];
  vi.stubGlobal('fetch', async (_url: string, init: RequestInit) => {
    const range = new Headers(init.headers).get('Range') ?? '';
    ranges.push(range);
    const [from, to] = range.slice('bytes='.length).split('-').map(Number);
    if (from >= data.length) {
      return new Response(null, { status: 416, headers: { 'Content-Range': `bytes */${data.length}` } });
    }
    const end = Math.min(from + step, to + 1, data.length);
    return new Response(data.slice(from, end), {
      status: 206,
      headers: { 'Content-Range': `bytes ${from}-${end - 1}/${data.length}` },
    });
  });
  return ranges;
}

afterEach(() => vi.unstubAllGlobals());

describe('文本预览读取', () => {
  it('后端分段给时要拼完整，不这样会怎样：长文本只看得到第一段，还没有任何提示', async () => {
    const data = Uint8Array.from({ length: 1000 }, (_, i) => i % 251);
    const ranges = server(data, 300);
    const head = await readHead('u', 4096);
    expect(head.bytes).toEqual(data);
    expect(head.total).toBe(1000);
    expect(ranges).toHaveLength(4);
  });

  it('超过上限就停，并给出总长，不这样会怎样：几个 GB 的日志把应用撑死', async () => {
    server(Uint8Array.from({ length: 1000 }, () => 65), 300);
    const head = await readHead('u', 500);
    expect(head.bytes).toHaveLength(500);
    expect(head.total).toBe(1000);
  });

  it('空文件是空的，不是打不开', async () => {
    server(new Uint8Array(), 300);
    expect(await readHead('u')).toEqual({ bytes: new Uint8Array(), total: 0 });
  });
});
