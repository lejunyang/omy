/** 已保存的公钥 / 密钥对清单，设置页、加密对话框、文件密钥对话框共用一份。
 *
 * 各处各自 `fileKeyList()` 的话，在加密对话框里新加的公钥要等关掉重开
 * 才会出现在别处，用户会以为没存上。 */
import { ref } from 'vue';
import * as api from './api';
import type { FileKeyInfo } from './types';

export const fileKeys = ref<FileKeyInfo[]>([]);

export async function refreshFileKeys(): Promise<FileKeyInfo[]> {
  fileKeys.value = await api.fileKeyList();
  return fileKeys.value;
}

/** 列表里显示的短指纹。`id` 就是公钥指纹（后端 blake2b 前 16 字节的十六进制）。
 *
 * 只露 8 位：够肉眼比对「对方念给我的是不是这一把」，整串 32 位没人会逐位核对。 */
export function shortFingerprint(id: string): string {
  const head = id.slice(0, 8).toUpperCase();
  return head.length === 8 ? `${head.slice(0, 4)} ${head.slice(4)}` : head;
}

/** 文件上存在、但本机没保存的公钥。前端算不了指纹，只能取文本末尾几位做区分。 */
export function unsavedTail(publicKey: string): string {
  return publicKey.slice(-6);
}

/** 公钥文本的格式校验，只用于输入时即时提示；校验码在后端保存时核对。
 *
 * 与 omy-core `decode_key` 的格式一致：前缀 + 48 位 URL 安全 base64（32 字节公钥 + 4 字节校验）。
 * 改那边的编码必须同步改这里，否则合法公钥会被这里挡住而按钮一直灰着。 */
export function looksLikePublicKey(text: string): boolean {
  return /^omy-public-v1:[A-Za-z0-9_-]{48}$/.test(text.trim());
}
