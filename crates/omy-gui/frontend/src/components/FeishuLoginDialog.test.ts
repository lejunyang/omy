import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h = vi.hoisted(() => ({ check:vi.fn(),start: vi.fn(), finish: vi.fn(), cancel: vi.fn(), open: vi.fn(), permission: vi.fn() }));
vi.mock('../api', () => ({ feishuAppCheck:h.check,feishuLoginStart:h.start,feishuLoginFinish:h.finish,feishuLoginCancel:h.cancel,feishuAuthorizationOpen:h.open,feishuPermissionOpen:h.permission,errCode:(e:{code:string})=>e?.code }));
vi.mock('../i18n',()=>({__v_isRef:false,t:(key:string)=>key,te:(key:string)=>key}));
import FeishuLoginDialog from './FeishuLoginDialog.vue';
const prompt={handle:'flow-test',prompt:{verification_uri:'https://accounts.feishu.cn/device',user_code:'TEST',expires_in:240,interval:5}};
const report={state:'ready',reason:'checked',app_id:'cli_test',requested_scopes:['drive:drive:readonly'],enabled_user_scopes:['drive:drive:readonly'],refresh_enabled:false,app_status:1,http_status:200,code:0,permission_url:'https://open.feishu.cn/app/cli_test/auth',issue:null};
beforeEach(()=>{ h.check.mockReset().mockResolvedValue({handle:'check-test',report});h.start.mockReset().mockResolvedValue(prompt);h.finish.mockReset().mockImplementation(()=>new Promise(()=>{}));h.cancel.mockReset().mockResolvedValue(undefined);h.permission.mockReset().mockResolvedValue(undefined);h.open.mockReset().mockResolvedValue(undefined); });
async function filled() {
  const w=mount(FeishuLoginDialog);
  await w.find('[data-feishu="app-id"]').setValue('cli_test');
  await w.find('[data-feishu="app-secret"]').setValue('SECRET-CANARY');
  await w.find('[data-feishu="app-check-button"]').trigger('click');await flushPromises();
  return w;
}
describe('FeishuLoginDialog',()=>{
  it('提交后清 App Secret，等待只显示公开授权提示，默认只读',async()=>{
    const w=await filled(); await w.find('form').trigger('submit');await flushPromises();
    expect(h.start).toHaveBeenCalledOnce(); // 否则按钮可能只改变外观而未调用授权。
    expect(h.check.mock.calls[0][0].appSecret).toBe(''); // 检查后前端也不能留应用秘密。
    expect(h.start.mock.calls[0][0].appSecret).toBe(''); // 授权只传后端短期句柄。
    expect(h.start.mock.calls[0][0].checkHandle).toBe('check-test'); // 防止检查与授权串用不同应用。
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
    expect(h.check.mock.calls.at(-1)[0].placeId).toBe('fs-test'); // 原位置只预检查，不能自动跳授权。
    expect(h.start).toHaveBeenCalledOnce(); // 后续打开已有位置时不能未经确认再次授权。
    expect(again.find('[data-feishu="app-secret"]').exists()).toBe(false); // 不能再把秘密回填WebView。
    again.unmount();
  });
  it('OAuth拒绝显示阶段数值码，不伪造权限开通入口或回显秘密',async()=>{
    h.finish.mockRejectedValue({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'token_poll',reason:'access_denied',code:24680,http_status:400},detail:'SECRET-CANARY'}});
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('feishu.stage_token_poll'); // 否则仍只剩笼统失败。
    expect(w.find('[data-feishu="error-code"]').text()).toContain('24680'); // 数值码保留供支持排查。
    expect(w.text()).not.toContain('feishu.oauth_boundary'); // 删除用户明确拒绝的边界声明。
    expect(w.text()).not.toContain('HTTP 400'); // 技术三元组不再直接塞给用户。
    expect(w.find('[data-feishu="permission-link"]').exists()).toBe(false); // 不能凭拒绝就引导扩权。
    expect(w.text()).not.toContain('SECRET-CANARY'); // 原始detail不能进界面。
    expect(w.emitted('done')).toBeUndefined(); // 没有令牌不能收编位置。
    w.unmount();
  });
  it('固定页面原因显示具体下一步而不是统称拒绝',async()=>{
    h.finish.mockRejectedValue({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'token_poll',reason:'app_owner_required',code:20096,http_status:400}}});
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('feishu.reason_app_owner_required'); // 错账号应让用户换到应用所有者，不应盲目重授权。
    expect(w.text()).not.toContain('feishu.reason_access_denied'); // 固定原因已取得时不能退回笼统拒绝。
    w.unmount();
  });
  it('申请设备授权失败也显示独立阶段，重新开始清旧诊断',async()=>{
    h.start.mockRejectedValueOnce({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'device_request',reason:'invalid_client',code:20002,http_status:400}}});
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('feishu.stage_device_request'); // 不能把首步失败当轮询拒绝。
    expect(h.finish).not.toHaveBeenCalled(); // begin失败不能轮询。
    await w.find('[data-feishu="app-secret"]').setValue('NEW-SECRET');await w.find('[data-feishu="app-check-button"]').trigger('click');await flushPromises();await w.find('form').trigger('submit');await flushPromises();
    expect(w.find('[data-feishu="oauth-diagnostic"]').exists()).toBe(false); // 旧诊断不得串到新流程。
    expect(w.find('[data-feishu="waiting"]').exists()).toBe(true);
    w.unmount();
  });
  it('初次先检查，缺scope仍能主动生成开通并授权链接',async()=>{
    h.check.mockResolvedValue({handle:'check-test',report:{...report,state:'missing',reason:'work_scope_missing',enabled_user_scopes:[],issue:{kind:'application_scope',app_id:'cli_test',required_any:['drive:drive:readonly'],permission_url:report.permission_url,qr:null}}});
    const w=await filled();
    expect(h.start).not.toHaveBeenCalled(); // 初次查询不能副作用触发OAuth。
    expect(w.find('[data-feishu="start"]').attributes('disabled')).toBeUndefined(); // 飞书设备页能开通scope，不能先阻断这个入口。
    expect(w.text()).toContain('feishu.app_state_missing'); // 不能假装未检查或检查成功。
    expect(w.find('[data-feishu="app-permission-open"]').classes()).toContain('pri'); // 缺权限时主按钮必须是去开通，而不是授权。
    expect(w.find('[data-feishu-scope="drive:drive:readonly"] .mark').text()).toBe('✕'); // 缺项要逐条标出，不能只给一句笼统提示。
    await w.find('form').trigger('submit');await flushPromises();
    expect(h.start).toHaveBeenCalledOnce(); // 缺项结果仍绑定检查句柄后才请求设备页。
    w.unmount();
  });
  it('停用应用继续阻止授权',async()=>{
    h.check.mockResolvedValue({handle:'check-test',report:{...report,state:'missing',reason:'app_unavailable',app_status:0}});
    const w=await filled();
    expect(w.find('[data-feishu="start"]').attributes('disabled')).toBeDefined(); // 可开通scope不能绕过应用停用。
    await w.find('form').trigger('submit');await flushPromises();
    expect(h.start).not.toHaveBeenCalled(); // 后端前端都应阻断真实设备请求。
    w.unmount();
  });
  it('管理查询受限仍可主动生成带范围链接，无需手工核对声明',async()=>{
    h.check.mockResolvedValue({handle:'check-test',report:{...report,state:'unavailable',reason:'management_scope_required',enabled_user_scopes:[],refresh_enabled:null,app_status:null,code:99991672}});
    const w=await filled();
    expect(w.text()).toContain('feishu.app_state_unavailable'); // 查询受限仍有具体说明。
    expect(w.find('[data-feishu="start"]').attributes('disabled')).toBeUndefined(); // 查询附加管理权限不能挡住用户主动授权。
    expect(w.find('[data-feishu="app-manual"]').exists()).toBe(false); // 去掉无验证能力的人工声明。
    expect(h.start).not.toHaveBeenCalled(); // 检查按钮本身仍不能自动授权。
    await w.find('form').trigger('submit');await flushPromises();
    expect(h.start.mock.calls[0][0].checkHandle).toBe('check-test'); // 主动授权仍绑定原应用凭据。
    w.unmount();
  });
  it('复查失败作废旧通过结果，不能沿旧句柄直接授权',async()=>{
    const w=await filled();
    h.check.mockRejectedValueOnce({code:'feishu_oauth_failed'});
    await w.find('[data-feishu="app-check-button"]').trigger('click');await flushPromises();
    expect(h.check.mock.calls.at(-1)[0].checkHandle).toBe('check-test'); // 凭据复用只经后端句柄。
    expect(w.find('[data-feishu="start"]').exists()).toBe(false); // 网络复查失败不等于旧结果仍有效。
    expect(w.find('[data-feishu="app-secret"]').exists()).toBe(true); // 必须重新输入并检查，而非悄悄放行。
    await w.find('form').trigger('submit');await flushPromises();
    expect(h.start).not.toHaveBeenCalled(); // 旧通过结果必须确实不可再用于授权。
    w.unmount();
  });
  it('浏览器打开完成清等待提示，启动错误有短反馈',async()=>{
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    await w.find('[data-feishu="open"]').trigger('click');await flushPromises();
    expect(w.find('[data-feishu="link-status"]').exists()).toBe(false); // 成功调度去掉长篇自我辩解。
    h.open.mockRejectedValueOnce({code:'feishu_open_failed'});await w.find('[data-feishu="open"]').trigger('click');await flushPromises();
    expect(w.find('[data-feishu="error"]').text()).toBe('feishu_open_failed'); // 用户需看到失败而非按钮没反应。
    w.unmount();
  });
  it('只填AppID即可打开开通页，不请求秘密或用户授权',async()=>{
    const w=mount(FeishuLoginDialog);
    await w.find('[data-feishu="app-id"]').setValue('cli_test');
    await w.find('[data-feishu="setup-open"]').trigger('click');await flushPromises();
    expect(h.permission).toHaveBeenCalledWith('cli_test',[],false,undefined); // 未检查时由后端补全含管理权限的组合，前端不传 scope。
    expect(h.check).not.toHaveBeenCalled();expect(h.start).not.toHaveBeenCalled(); // 打开后台不能副作用授权或凭空查询。
    expect(w.find('[data-feishu="link-status"]').exists()).toBe(false); // 开通页启动成功后保持界面简洁。
    w.unmount();
  });
  it('浏览器调度等待期间禁连点，界面显示请求中',async()=>{
    let done:()=>void=()=>{};
    h.open.mockImplementation(()=>new Promise<void>(resolve=>{done=resolve;}));
    const w=await filled();await w.find('form').trigger('submit');await flushPromises();
    await w.find('[data-feishu="open"]').trigger('click');
    expect(w.find('[data-feishu="open"]').attributes('disabled')).toBeDefined(); // 系统慢时不能重复开多次。
    expect(w.find('[data-feishu="link-status"]').text()).toBe('feishu.opening_browser'); // IPC等待不能表现为完全无反应。
    await w.find('[data-feishu="open"]').trigger('click');
    expect(h.open).toHaveBeenCalledOnce(); // 禁用必须确实阻断重复请求。
    done();await flushPromises();
    expect(w.find('[data-feishu="open"]').attributes('disabled')).toBeUndefined(); // 完成后要恢复可用。
    w.unmount();
  });
  it('平台策略拒绝（21001）显示具体原因，不再让用户按错误码自查',async()=>{
    h.check.mockRejectedValue({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'app_check',reason:'platform_policy',code:21001,http_status:200}}});
    const w=await filled();
    expect(w.find('[data-feishu="oauth-diagnostic"]').text()).toContain('feishu.reason_platform_policy'); // 否则用户以为是配置问题，反复开通权限、发布版本。
    expect(w.find('[data-feishu="error-permission-open"]').exists()).toBe(false); // 开通权限解决不了策略拒绝，不能给出误导入口。
    w.unmount();
  });
  it('检查阶段权限错误直接提供当前应用的带范围入口',async()=>{
    h.check.mockRejectedValue({code:'feishu_oauth_failed',params:{oauth_diagnostic:{stage:'app_check',reason:'invalid_scope',code:21001,http_status:400}}});
    const w=await filled();
    expect(w.find('[data-feishu="error-code"]').text()).toContain('21001'); // 实际错误码仍可用于支持排查。
    expect(w.find('[data-feishu="error-permission-open"]').exists()).toBe(true); // 检查失败不能只剩报错。
    await w.find('[data-feishu="error-permission-open"]').trigger('click');await flushPromises();
    expect(h.permission).toHaveBeenCalledWith('cli_test',[],false,undefined); // 自动填好范围，不要求用户手工查scope。
    expect(w.text()).not.toContain('feishu.oauth_boundary'); // 不再显示用户反感的免责声明。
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
  it('查不到清单时一键开通走检查句柄，清单不显示为未开通',async()=>{
    h.check.mockResolvedValue({handle:'check-test',report:{...report,state:'unavailable',reason:'management_scope_required',enabled_user_scopes:[],refresh_enabled:null,app_status:null,code:99991672}});
    const w=await filled();
    expect(w.find('[data-feishu-scope="drive:drive:readonly"] .mark').text()).toBe('?'); // 查不到不等于没开通，标 ✕ 会把用户引向错误方向。
    expect(w.find('[data-feishu="check-code"]').text()).toContain('99991672'); // 读不到清单时错误码是唯一线索，必须显示。
    await w.find('[data-feishu="app-permission-open"]').trigger('click');await flushPromises();
    expect(h.permission).toHaveBeenCalledWith('cli_test',[],false,'check-test'); // 必须用后端按检查原因算好的链接，否则丢掉管理权限。
    w.unmount();
  });
  it('去后台开通后切回窗口自动复查，就绪后不再重复请求',async()=>{
    h.check.mockResolvedValueOnce({handle:'check-test',report:{...report,state:'missing',reason:'work_scope_missing',enabled_user_scopes:[]}});
    const w=await filled();
    window.dispatchEvent(new Event('focus'));await flushPromises();
    expect(h.check).toHaveBeenCalledTimes(1); // 没去过后台时切窗口不能发请求。
    await w.find('[data-feishu="app-permission-open"]').trigger('click');await flushPromises();
    window.dispatchEvent(new Event('focus'));await flushPromises();
    expect(h.check).toHaveBeenCalledTimes(2); // 回来后要自动复查，否则用户以为开通没生效。
    expect(h.check.mock.calls[1][0].checkHandle).toBe('check-test'); // 复查只经后端句柄，不回填秘密。
    expect(w.find('[data-feishu="start"]').classes()).toContain('pri'); // 复查就绪后主按钮变为授权。
    window.dispatchEvent(new Event('focus'));await flushPromises();
    expect(h.check).toHaveBeenCalledTimes(2); // 已就绪不能每次切窗口都再查。
    w.unmount();
  });
  it('修改应用信息回到表单并作废检查句柄',async()=>{
    const w=await filled();
    await w.find('[data-feishu="edit"]').trigger('click');await flushPromises();
    expect(h.cancel).toHaveBeenCalledWith('check-test'); // 旧句柄不作废，改了应用后仍可能沿用旧凭据授权。
    expect((w.find('[data-feishu="app-id"]').element as HTMLInputElement).value).toBe('cli_test'); // 回到表单要保留已填内容。
    expect((w.find('[data-feishu="app-secret"]').element as HTMLInputElement).value).toBe(''); // 秘密不能留在前端。
    w.unmount();
  });
});
