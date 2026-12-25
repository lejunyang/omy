/** 文本预览的读取。
 *
 * 分段取而不是一次 `fetch` 整个文件：日志、数据库导出这类文本动辄几个 GB，整份
 * 塞进页面会让应用卡死。只显示开头的话必须说出来，否则用户会以为文件就这么长。
 */

/** 一次预览最多显示多少字节。 */
export const TEXT_LIMIT = 8 * 1024 * 1024;

export interface TextHead {
  bytes: Uint8Array;
  /** 文件一共多少字节。比 `bytes` 长就说明后面还有没显示的。 */
  total: number;
}

/** 取文件开头，最多 `limit` 字节。 */
export async function readHead(url: string, limit = TEXT_LIMIT): Promise<TextHead> {
  const parts: Uint8Array[] = [];
  let got = 0;
  let total = limit;
  // 后端每次只给一段（2 MiB），给多少由它决定，所以按实际收到的接着要
  while (got < Math.min(limit, total)) {
    const r = await fetch(url, { headers: { Range: `bytes=${got}-${limit - 1}` } });
    // 空文件没有任何区间可取，后端按协议回 416
    if (r.status === 416 && r.headers.get('Content-Range')?.endsWith('/0')) {
      total = 0;
      break;
    }
    if (!r.ok) throw new Error(String(r.status));
    const part = new Uint8Array(await r.arrayBuffer());
    total = Number(r.headers.get('Content-Range')?.split('/')[1] ?? part.length);
    if (part.length === 0) break;
    parts.push(part);
    got += part.length;
  }
  const bytes = new Uint8Array(got);
  let at = 0;
  for (const p of parts) {
    bytes.set(p, at);
    at += p.length;
  }
  return { bytes, total };
}
