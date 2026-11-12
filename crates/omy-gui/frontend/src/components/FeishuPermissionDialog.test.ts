import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
const h=vi.hoisted(()=>({check:vi.fn(),open:vi.fn(),copy:vi.fn()}));
vi.mock('../api',()=>({feishuPermissionCheck:h.check,feishuPermissionOpen:h.open,errCode:(e:{code:string})=>e?.code}));
vi.mock('../i18n',()=>({__v_isRef:false,t:(key:string)=>key,te:(key:string)=>key}));
import FeishuPermissionHelp from './FeishuPermissionHelp.vue';
import FeishuPermissionDialog from './FeishuPermissionDialog.vue';
const issue={kind:'authorization_scope' as const,app_id:'cli_test',required_any:['drive:drive'],permission_url:'https://open.feishu.cn/app/cli_test/auth',qr:{size:2,modules:[true,false,false,true]}};
const report={app_id:'cli_test',root_folder:'root',configured_writable:false,granted_scopes:['drive:drive:readonly'],checks:[{operation:'upload',granted:false,required_any:['drive:drive']}],refresh_granted:false,directory_access:'readable',issue};
beforeEach(()=>{h.open.mockReset().mockResolvedValue(undefined);h.check.mockReset().mockResolvedValue(report);h.copy.mockReset().mockResolvedValue(undefined);Object.defineProperty(navigator,'clipboard',{configurable:true,value:{writeText:h.copy}});});
describe('飞书权限恢复',()=>{
  it('链接和二维码同源，打开只传应用与scope；四模块安静区不被压掉',async()=>{
    const w=mount(FeishuPermissionHelp,{props:{issue}});
    await w.find('[data-feishu="permission-open"]').trigger('click');
    expect(h.open).toHaveBeenCalledWith('cli_test',['drive:drive']); // 不能把任意URL交给后端启动。
    await w.find('[data-feishu="permission-copy"]').trigger('click');
    expect(h.copy).toHaveBeenCalledWith(issue.permission_url); // 复制与提示必须一致。
    await w.find('[data-feishu="permission-qr-toggle"]').trigger('click');
    expect(w.find('svg').attributes('viewBox')).toBe('0 0 10 10'); // 四周各四格留白，不然手机难识别。
    expect(w.findAll('svg rect').slice(1).map(r=>[r.attributes('x'),r.attributes('y')])).toEqual([['4','4'],['5','5']]); // 不能画错矩阵坐标。
    w.unmount();
  });
  it('资源拒绝不诱导申请scope，不显示开通链接/二维码',()=>{
    const w=mount(FeishuPermissionHelp,{props:{issue:{...issue,kind:'resource',permission_url:null,qr:null,required_any:[]}}});
    expect(w.find('[data-feishu="permission-open"]').exists()).toBe(false); // 文件权限不能靠扩权解决。
    expect(w.text()).toContain('feishu.issue_resource');w.unmount();
  });
  it('检查显示API授权与只读配置，重新检查不会偷偷重新授权',async()=>{
    const w=mount(FeishuPermissionDialog,{props:{placeId:'fs-test',name:'云盘'}});await flushPromises();
    expect(h.check).toHaveBeenCalledWith('fs-test'); // 必须检查指定位置。
    expect(w.text()).toContain('feishu.config_readonly'); // 有scope也不能改只读配置。
    expect(w.text()).toContain('feishu.resource_unchecked'); // 不可宣称上传资源权限已验证。
    await w.find('[data-feishu="permission-recheck"]').trigger('click');await flushPromises();
    expect(h.check).toHaveBeenCalledTimes(2);expect(w.emitted('reauthorize')).toBeUndefined(); // 只读检查不是授权写操作。
    await w.find('[data-feishu="reauthorize"]').trigger('click');
    expect(w.emitted('reauthorize')).toEqual([['fs-test']]);w.unmount();
  });
  it('关闭后迟到的检查不会重新弹出恢复状态',async()=>{
    let done:(v:typeof report)=>void=()=>{};h.check.mockImplementation(()=>new Promise(resolve=>{done=resolve;}));
    const w=mount(FeishuPermissionDialog,{props:{placeId:'fs-test'}});w.unmount();done(report);await flushPromises();
    expect(w.emitted('reauthorize')).toBeUndefined(); // 关弹窗后不能自动发起登录。
  });
});
