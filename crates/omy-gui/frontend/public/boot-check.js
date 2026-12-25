/* 界面启动不了时说明原因，而不是留一片空白。
 *
 * 旧 WebView 读不懂 app.js 的语法时，整个文件一行都不会执行，在里面做检查没有用，
 * 所以单独放一个文件，在 index.html 里先于 app.js 加载。
 *
 * 只能写 ES5（boot-check.test.ts 会拦）：它要在读不懂 app.js 的 WebView 上运行。
 * 放在 public/ 里原样输出，构建不会替它转换语法；也不能内联进 index.html，会被
 * CSP 的 script-src 'self' 挡掉。文案写在这里而不走 i18n，因为 i18n 就在 app.js 里。
 */
(function () {
  'use strict';

  var shown = false;

  function chinese() {
    var lang = '';
    try {
      lang = localStorage.getItem('omy.lang') || '';
    } catch (e) {
      /* 读不到就按系统语言 */
    }
    return /^zh/i.test(lang || navigator.language || '');
  }

  function advice() {
    var zh = chinese();
    // 与 vite.config.ts 的 build.target（es2022）同一条线：有它的 WebView 都读得懂 app.js
    if (typeof Object.hasOwn === 'function') {
      return zh ? '请重新打开 omy。每次都这样的话，请把下面这行反馈给我们。' : 'Please reopen omy. If this keeps happening, report the line below.';
    }
    var found = /Chrome\/(\d+)/.exec(navigator.userAgent);
    var version = found ? (zh ? '（版本 ' + found[1] + '）' : ' (version ' + found[1] + ')') : '';
    if (/Android/.test(navigator.userAgent)) {
      return zh
        ? '系统的网页组件 WebView 太旧了' + version + '。请在应用商店更新「Android System WebView」和 Chrome，然后重新打开 omy。'
        : 'The system WebView is too old' + version + '. Update "Android System WebView" and Chrome in your app store, then reopen omy.';
    }
    return zh
      ? '系统的网页组件太旧了' + version + '。请更新系统，然后重新打开 omy。'
      : 'The system web component is too old' + version + '. Update your system, then reopen omy.';
  }

  function line(parent, tag, text, css) {
    var el = document.createElement(tag);
    el.textContent = text;
    el.style.cssText = css;
    parent.appendChild(el);
  }

  function show(detail) {
    var app = document.getElementById('app');
    // #app 里已经有东西说明界面起来了，之后的错误归应用自己处理。提示也放在 #app 里：
    // 万一只是虚惊一场，Vue 挂载时会先清空它
    if (shown || !app || app.firstChild) return;
    shown = true;
    var box = document.createElement('div');
    box.setAttribute('data-boot-error', '');
    box.style.cssText = 'position:fixed;top:0;right:0;bottom:0;left:0;overflow:auto;padding:64px 24px;background:#1f1f1f;color:#f2f2f2;font:16px/1.6 sans-serif';
    line(box, 'h1', chinese() ? '界面没能启动' : 'omy could not start', 'margin:0 0 12px;font-size:20px');
    line(box, 'p', advice(), 'margin:0 0 16px');
    if (detail) line(box, 'p', detail, 'margin:0;font-size:13px;color:#a8a8a8;word-break:break-word');
    app.appendChild(box);
  }

  // 用捕获阶段：app.js 加载失败的事件只在 <script> 上触发，不会冒泡
  window.addEventListener('error', function (e) {
    var el = e.target;
    // 图片之类加载失败也会到这里；脚本运行出错时目标是 window，没有标签名
    if (el && el.tagName && el.tagName !== 'SCRIPT') return;
    show(e.message || '');
  }, true);
  window.addEventListener('unhandledrejection', function (e) {
    show(String((e.reason && e.reason.message) || e.reason || ''));
  });
  // 更旧的 WebView 不认识 type="module"，会直接跳过 app.js，连错误都没有
  if (!('noModule' in document.createElement('script'))) {
    document.addEventListener('DOMContentLoaded', function () { show(''); });
  }
})();
