import { ref } from 'vue';
import type { FeishuPermissionIssue } from './types';

/** 全局恢复入口只有公开权限提示，不保存应用秘密或令牌。 */
export const permissionDialog = ref<{ issue?: FeishuPermissionIssue; placeId?: string; name?: string } | null>(null);
export function permissionIssueFrom(error: unknown): FeishuPermissionIssue | null {
  if (!error || typeof error !== 'object') return null;
  const e = error as { code?: string; params?: { permission_issue?: FeishuPermissionIssue } };
  return e.code === 'feishu_permission_required' ? e.params?.permission_issue || null : null;
}
