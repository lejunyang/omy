import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ start: vi.fn(), finish: vi.fn(), cancel: vi.fn(), open: vi.fn() }));
vi.mock('../api', () => ({ feishuLoginStart:h.start,feishuLoginFinish:h.finish,feishuLoginCancel:h.cancel,feishuAuthorizationOpen:h.open,feishuPermissionOpen:vi.fn(),errCode:(e:{code:string})=>e?.code }));
vi.mock('../i18n',()=>({__v_isRef:false,t:(key:string)=>key,te:(key:string)=>key}));
import FeishuLoginDialog from './FeishuLoginDialog.vue';
const prompt={handle:'flow-test',prompt:{verification_uri:'https://accounts.feishu.cn/device',user_code:'TEST',expires_in:240,interval:5}};
beforeEach(()=>{ h.start.mockReset().mockResolvedValue(prompt);h.finish.mockReset().mockImplementation(()=>new Promise(()=>{}));h.cancel.mockReset().mockResolvedValue(undefined);h.open.mockReset().mockResolvedValue(undefined); });
async function filled() {
  const w=mount(FeishuLoginDialog);
  await w.find('[data-feishu="app-id"]').setValue('cli_test');
  await w.find('[data-feishu="app-secret"]').setValue('SECRET-CANARY');
  return w;
}
describe('FeishuLoginDialog',()=>{
  it('提交后清 App Secret，等待只显示公开授权提示，默认只读',async()=>{
    const w=await filled(); await w.find('form').trigger('submit');await flushPromises();
    expect(h.start).toHaveBeenCalledOnce(); // 否则按钮可能只改变外观而未调用授权。
    expect(h.start.mock.calls[0][0].appSecret).toBe(''); // 已交给后端后不能仍在前端对象里留秘密。
    expect(h.start.mock.calls[0][0].writable).toBe(false); // 不能默认扩权。
    expect(w.text()).not.toContain('SECRET-CANARY');
    expect(w.find('[data-feishu="waiting"]').exists()).toBe(true);
    expect(h.finish).toHaveBeenCalledWith('flow-test');
    await w.find('[data-feishu="open"]').trigger('click');
    expect(h.open).toHaveBeenCalledWith('flow-test'); // 只能用后端校验后的流程句柄打开链接。
    w.unmount();
  });
  it('关闭取消轮询，迟到成功不能再触发添加',async()=>{
    let finish:(value:string)=>void=()=>{};
    h.finish.mockImplementation(()=>new Promise<string>(resolve=>{finish=resolve;}));
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    await w.find('[data-feishu="cancel"]').trigger('click');finish('place-test');await flushPromises();
    expect(h.cancel).toHaveBeenCalledWith('flow-test'); // 关弹窗不取消会留下隐形授权任务。
    expect(w.emitted('done')).toBeUndefined(); // 用户取消后不能回写新位置。
    w.unmount();
  });
  it('begin 在关闭后才返回时仍取消，不留下孤立流程',async()=>{
    let begin:(value:typeof prompt)=>void=()=>{};
    h.start.mockImplementation(()=>new Promise<typeof prompt>(resolve=>{begin=resolve;}));
    const w=await filled();await w.find('form').trigger('submit');w.unmount();begin(prompt);await flushPromises();
    expect(h.cancel).toHaveBeenCalledWith('flow-test'); // begin 边界也必须清理。
    expect(h.finish).not.toHaveBeenCalled();
  });
  it('缺权限保留恢复入口，不发 done，重新授权不在前端读取秘密',async()=>{
    h.finish.mockRejectedValue({code:'feishu_permission_required',params:{permission_issue:{kind:'authorization_scope',app_id:'cli_test',required_any:['drive:drive'],permission_url:'https://open.feishu.cn/app/cli_test/auth',qr:null}}});
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="permission-link"]').attributes('value')).toBe('https://open.feishu.cn/app/cli_test/auth'); // 否则缺权限只剩错误文字。
    expect(w.emitted('done')).toBeUndefined(); // 不完整授权不能落为成功。
    w.unmount();
    const again=mount(FeishuLoginDialog,{props:{placeId:'fs-test'}});await flushPromises();
    expect(h.start.mock.calls.at(-1)[0].placeId).toBe('fs-test'); // 原位置标识交给后端读取受保护凭据。
    expect(again.find('[data-feishu="app-secret"]').exists()).toBe(false); // 不能再把秘密回填WebView。
    again.unmount();
  });
  it('OAuth拒绝显示阶段数值码，不伪造权限开通入口或回显秘密',async()=>{
    h.finish.mockRejectedValue({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'token_poll',reason:'access_denied',code:24680,http_status:400},detail:'SECRET-CANARY'}});
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('feishu.stage_token_poll'); // 否则仍只剩笼统失败。
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('access_denied / HTTP 400 / 24680'); // 数值码不可丢。
    expect(w.find('[data-feishu="permission-link"]').exists()).toBe(false); // 不能凭拒绝就引导扩权。
    expect(w.text()).not.toContain('SECRET-CANARY'); // 原始detail不能进界面。
    expect(w.emitted('done')).toBeUndefined(); // 没有令牌不能收编位置。
    w.unmount();
  });
  it('申请设备授权失败也显示独立阶段，重新开始清旧诊断',async()=>{
    h.start.mockRejectedValueOnce({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'device_request',reason:'invalid_client',code:20002,http_status:400}}});
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('feishu.stage_device_request'); // 不能把首步失败当轮询拒绝。
    expect(h.finish).not.toHaveBeenCalled(); // begin失败不能轮询。
    await w.find('[data-feishu="app-secret"]').setValue('NEW-SECRET');await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').exists()).toBe(false); // 旧诊断不得串到新流程。
    expect(w.find('[data-feishu="waiting"]').exists()).toBe(true);
    w.unmount();
  });
  it('真实成功才发 done，失败仍可重新授权',async()=>{
    h.finish.mockResolvedValue('place-test');
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.emitted('done')).toEqual([['place-test']]); // 有链接不等于已登录。
    w.unmount();
    h.finish.mockRejectedValue({code:'feishu_token_type'});
    const fail=await filled();await fail.find('form').trigger('submit');await flushPromises();
    expect(fail.find('[data-feishu="error"]').text()).toBe('feishu_token_type');
    expect(fail.emitted('done')).toBeUndefined();
    fail.unmount();
  });
});
