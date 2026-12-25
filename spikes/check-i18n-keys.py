"""检查前端用到的 i18n 键与后端返回的错误码是否都有文案。

缺键的症状是界面上直接显示 `remote.readonly` 这种原始键名——
构建不会报错，测试也不会失败，只有肉眼看到才发现。
"""
import json, io, re, glob, os

# 路径由本文件位置推出，不能写死。
#
# 原来写的是绝对路径 E:\Projects\omy\...，有两个后果：
# 一是在 CI 的 Linux runner 上直接 FileNotFoundError；二是在 worktree 里跑时
# 它读的是**另一个** worktree 的文案文件，于是「检查通过」检查的根本不是
# 当前这份代码——这种假通过比报错更危险。
_here = os.path.dirname(os.path.abspath(__file__))
base = os.path.join(os.path.dirname(_here), 'crates', 'omy-gui', 'frontend')
_locales = os.path.join(base, 'public', 'locales')

loc = json.load(io.open(os.path.join(_locales, 'zh-CN.json'), encoding='utf-8'))
errloc = json.load(io.open(os.path.join(_locales, 'zh-CN.errors.json'), encoding='utf-8'))


def flat(d, prefix=''):
    out = set()
    for k, v in d.items():
        full = f'{prefix}{k}'
        if isinstance(v, dict):
            out |= flat(v, full + '.')
        else:
            out.add(full)
    return out


have = flat(loc)
haveerr = set(errloc.keys())

# i18n.t('x.y') / i18n.tn('x.y', n) / i18n.te('code')
# `import * as i18n` 之后写 i18n.t，也有几处把 t 单独取出来用
pat_t = re.compile(r"(?<![\w.])(?:i18n\.)?t\(\s*'([a-zA-Z0-9_]+(?:\.[a-zA-Z0-9_]+)+)'")
pat_tn = re.compile(r"i18n\.tn\(\s*'([a-zA-Z0-9_.]+)'")
pat_e = re.compile(r"i18n\.te\(\s*'([a-zA-Z0-9_.]+)'")

# te 的第二个参数是兜底文案，直接写键名的话界面上显示的就是键名
pat_raw = re.compile(r"i18n\.te\([^\n]*?,\s*'([a-zA-Z0-9_.]+)'\s*\)")

# te 两处都找，见 i18n.ts
haveerr_all = haveerr | {k[len('errors.'):] for k in have if k.startswith('errors.')}

missing = []
missing_err = []
raw_fallback = []
sources = [f for ext in ('vue', 'ts')
           for f in glob.glob(os.path.join(base, 'src', '**', f'*.{ext}'), recursive=True)
           if '.test.' not in os.path.basename(f)]
if not sources:
    raise SystemExit('没有找到任何前端源码，检查的目录不对')
for f in sources:
    s = io.open(f, encoding='utf-8').read()
    name = os.path.basename(f)
    for k in pat_t.findall(s):
        if k not in have:
            missing.append((name, k))
    # 复数键存成 x_one / x_other 两条，两条都要在
    for k in pat_tn.findall(s):
        for suffix in ('_one', '_other'):
            if f'{k}{suffix}' not in have:
                missing.append((name, f'{k}{suffix}'))
    for k in pat_e.findall(s):
        if k not in haveerr_all:
            missing_err.append((name, k))
    for k in pat_raw.findall(s):
        raw_fallback.append((name, k))

# 后端返回的错误码。漏翻的表现是用户只看到「内部错误」，不知道该怎么办
pat_rs = re.compile(r'(?:CmdError::(?:code|with)|TaskState::failed)\(\s*"([a-z0-9_]+)"')
# 这几个文件把错误码当字符串放在结果里带回去，不经过 CmdError
pat_rs_str = re.compile(r'(?:map_err\(\|_\| |Err\(|failed\.push\(\(\S+, |code: )String::from\("([a-z0-9_]+)"\)')
_rust = os.path.join(os.path.dirname(base), 'src')
for f in glob.glob(os.path.join(_rust, '**', '*.rs'), recursive=True):
    s = io.open(f, encoding='utf-8').read().split('#[cfg(test)]\nmod tests')[0]
    for k in pat_rs.findall(s) + pat_rs_str.findall(s):
        if k not in haveerr_all:
            missing_err.append((os.path.basename(f), k))

# 占位符必须写成 {{name}}：i18n.js 的 interpolate 只认双花括号。
# 写成单花括号不会报任何错，界面上直接显示字面量 {n}——而且这类文案往往
# 出现在不常走的路径上（批量加密、连上远端设备），平时根本看不到
pat_single = re.compile(r'(?<!\{)\{(\w+)\}(?!\})')
bad_ph = []
for locname in ('zh-CN', 'en'):
    data = json.load(io.open(os.path.join(_locales, f'{locname}.json'), encoding='utf-8'))

    def walk_ph(node, prefix=''):
        if isinstance(node, dict):
            for k, v in node.items():
                walk_ph(v, f'{prefix}.{k}' if prefix else k)
        elif isinstance(node, str):
            found = pat_single.findall(node)
            if found:
                bad_ph.append((locname, prefix, found))

    walk_ph(data)

# 中英键集合必须完全一致：缺一边的话切语言时那一处显示原始键名
en_ui = flat(json.load(io.open(os.path.join(_locales, 'en.json'), encoding='utf-8')))
en_err = set(json.load(io.open(os.path.join(_locales, 'en.errors.json'), encoding='utf-8')))
ui_diff = have ^ en_ui
err_diff = haveerr ^ en_err

if missing:
    print('MISSING UI KEYS:')
    for n, k in sorted(set(missing)):
        print(f'  {n}: {k}')
if missing_err:
    print('MISSING ERROR KEYS:')
    for n, k in sorted(set(missing_err)):
        print(f'  {n}: {k}')
if bad_ph:
    print('SINGLE-BRACE PLACEHOLDERS (interpolate 只认 {{name}}):')
    for locname, path, found in bad_ph:
        print(f'  {locname}: {path}  {found}')
if ui_diff:
    print('UI KEY SET MISMATCH zh-CN vs en:')
    for k in sorted(ui_diff):
        print(f'  {k}  （只在 {"zh-CN" if k in have else "en"}）')
if raw_fallback:
    print('RAW KEY PASSED AS FALLBACK TEXT（要写成 i18n.t(...)）:')
    for n, k in sorted(set(raw_fallback)):
        print(f'  {n}: {k}')
if err_diff:
    print('ERROR KEY SET MISMATCH zh-CN vs en:')
    for k in sorted(err_diff):
        print(f'  {k}  （只在 {"zh-CN" if k in haveerr else "en"}）')

if not (missing or missing_err or raw_fallback or bad_ph or ui_diff or err_diff):
    print(f'all keys present ({len(have)} ui, {len(haveerr)} err)')
else:
    raise SystemExit(1)
