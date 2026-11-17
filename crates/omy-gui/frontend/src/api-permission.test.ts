import { beforeEach, describe, expect, it, vi } from 'vitest';
const h=vi.hoisted(()=>({invoke:vi.fn(),listen:vi.fn()}));
vi.mock('@tauri-apps/api/core',()=>({invoke:h.invoke}));
vi.mock('@tauri-apps/api/event',()=>({listen:h.listen}));
vi.mock('@tauri-apps/api/webview',()=>({getCurrentWebview:vi.fn()}));
import * as api from './api';
import { permissionDialog } from './feishu-permissions';
const issue={kind:'application_scope' as const,app_id:'cli_test',required_any:['drive:drive'],permission_url:'https://open.feishu.cn/app/cli_test/auth',qr:null};
const error={code:'feishu_permission_required',params:{permission_issue:issue}};
beforeEach(()=>{h.invoke.mockReset();permissionDialog.value=null;});
describe('IPC权限恢复统一入口',()=>{
  it('初填权限范围只传工作模式，由Rust统一生成',async()=>{
    h.invoke.mockResolvedValue(undefined);
    await api.feishuPermissionOpen('cli_test',[],true);
    expect(h.invoke).toHaveBeenCalledWith('feishu_permission_open',{appId:'cli_test',scopes:[],writable:true,checkHandle:null}); // 前端不能重复维护scope组合而落后后端。
  });
  it('普通操作保留原始错误并打开当前应用恢复入口',async()=>{
    h.invoke.mockRejectedValue(error);
    await expect(api.remoteEffectiveCaps('fs-test','')).rejects.toEqual(error); // 调用方仍需处理失败，不能把诊断变成功。
    expect(permissionDialog.value?.issue).toEqual(issue); // 普通上传/浏览不能只剩通用错误文字。
  });
  it('授权错误由授权框显示，不再重复弹全局框',async()=>{
    h.invoke.mockRejectedValue(error);
    await expect(api.feishuLoginFinish('flow')).rejects.toEqual(error);
    expect(permissionDialog.value).toBeNull(); // 两个弹窗会挡住重授权输入。
  });
  it('逐项上传的部分成功不被错误弹窗吞掉',async()=>{
    const results=[{ok:true,id:'new'},{ok:false,permission_issue:issue}];h.invoke.mockResolvedValue(results);
    await expect(api.remoteUpload('fs-test','',['a'])).resolves.toEqual(results); // 已上传结果必须保留。
    expect(permissionDialog.value).toEqual({issue,placeId:'fs-test'}); // 逐项失败同样要有恢复入口。
  });
});
