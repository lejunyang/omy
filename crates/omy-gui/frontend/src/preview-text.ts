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

/** 解出文字。先认开头的编码标记，再试 UTF-8，都不是就按中文老编码 GB18030。
 *
 * 十几年前的 txt 小说、字幕和记事本文件多半是 GBK，一律当 UTF-8 的话满屏都是
 * 「�」。GBK 是 GB18030 的子集，用后者两种都认得。
 *
 * 末尾可能正好截在一个字中间，用 `stream` 让它忽略那半个字，不当成解码失败。
 */
export function decodeText(bytes: Uint8Array): string {
  const strict = (label: string) =>
    new TextDecoder(label, { fatal: true }).decode(bytes, { stream: true });
  if (bytes[0] === 0xff && bytes[1] === 0xfe) return new TextDecoder('utf-16le').decode(bytes);
  if (bytes[0] === 0xfe && bytes[1] === 0xff) return new TextDecoder('utf-16be').decode(bytes);
  for (const label of ['utf-8', 'gb18030']) {
    try {
      return strict(label);
    } catch {
      /* 不是这种编码，试下一种 */
    }
  }
  // 西文老编码，任何字节都有对应的字符
  return new TextDecoder('windows-1252').decode(bytes);
}
