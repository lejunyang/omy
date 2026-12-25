/**
 * 界面启动不了时的提示（public/boot-check.js）。
 *
 * 不这样会怎样：系统 WebView 太旧的手机上，打开 omy 只有一片黑，用户不知道
 * 该更新什么，只会以为应用坏了。
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const read = (p: string) => readFileSync(resolve(process.cwd(), p), 'utf8');
const source = read('public/boot-check.js');
const notice = () => document.querySelector('[data-boot-error]');
const fail = (message: string) => window.dispatchEvent(new ErrorEvent('error', { message }));

describe('启动检查', () => {
  const added: Parameters<typeof window.addEventListener>[] = [];

  /** 只对脚本隐藏 Object.hasOwn：真的删掉的话，测试环境自己也用不了。 */
  function install(old = false) {
    const add = window.addEventListener.bind(window);
    const spy = vi.spyOn(window, 'addEventListener').mockImplementation((...args: Parameters<typeof add>) => {
      added.push(args);
      add(...args);
    });
    new Function('Object', source)(old ? {} : Object);
    spy.mockRestore();
  }

  beforeEach(() => {
    document.body.innerHTML = '<div id="app"></div>';
    localStorage.setItem('omy.lang', 'zh-CN');
  });
  afterEach(() => {
    for (const args of added.splice(0)) window.removeEventListener(...args);
    localStorage.clear();
  });

  it('旧 WebView 读不懂 app.js 时说清楚要更新什么', () => {
    install(true);
    fail("Uncaught SyntaxError: Unexpected token '='");
    expect(notice()?.textContent).toContain('太旧');
    // 不这样会怎样：反馈问题时没有任何线索
    expect(notice()?.textContent).toContain("Unexpected token '='");
  });

  it('WebView 够新时不怪 WebView', () => {
    install();
    // 不这样会怎样：我们自己的缺陷被说成系统太旧，用户白白去更新系统
    window.dispatchEvent(Object.assign(new Event('unhandledrejection'), { reason: new Error('boom') }));
    expect(notice()?.textContent).toContain('boom');
    expect(notice()?.textContent).not.toContain('太旧');
  });

  it('界面起来以后不再插手', () => {
    install();
    document.getElementById('app')!.innerHTML = '<main></main>';
    // 不这样会怎样：用到一半的一个小错误，会把整个界面盖住
    fail('ResizeObserver loop limit exceeded');
    expect(notice()).toBeNull();
  });

  it('脚本自己在旧 WebView 上也能运行', () => {
    const code = source.replace(/\/\*[\s\S]*?\*\//g, '').replace(/^\s*\/\/.*$/gm, '');
    // 不这样会怎样：检查脚本先语法错误，又回到一片空白
    expect(code.match(/=>|\b(?:const|let|class|async|await)\b|`|\?\.|\?\?|\.\.\./g)).toBeNull();
    const html = read('index.html');
    expect(html.indexOf('boot-check.js')).toBeGreaterThan(0);
    expect(html.indexOf('boot-check.js')).toBeLessThan(html.indexOf('main.ts'));
  });
});
