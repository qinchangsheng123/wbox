# -*- coding: utf-8 -*-
"""默认面板配色回归（v2.23.0）：皮肤=整块面板，本文件只覆盖还活着的三块：

  [1] 三套内置配色：默认 / 暖灰 / 冷蓝，共用 metrics/radius，只换 token
  [2] 设置页配色行：三选分段、明暗两档（浅/深）落盘、老皮肤 id 回落默认
  [3] 高 DPI：切到任意配色后面板都不越界

临时 ABG_BASE + 临时配置，不碰生产配置；只 patch 实例级 app.note。
"""
import json
import os
import shutil
import sys
import tempfile
import tkinter as tk

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
# 换 ABG_BASE 后必须整组重摘：BASE/CFG 固化在 panel_env 等模块，
# 只 pop settings_gui 会让它拿到旧目录（test_plain_ui.py 同源坑）。
_RESET = ('settings_gui', 'panel_env', 'win_env', 'panel_state',
          'ui_gfx', 'ui_widgets')
TMP = tempfile.mkdtemp(prefix='abg_skin_panel_')
for name in ('icon-light.ico', 'icon-dark.ico'):
    src = os.path.join(ROOT, 'app', name)
    if os.path.isfile(src):
        shutil.copy(src, os.path.join(TMP, name))
with open(os.path.join(TMP, 'config.json'), 'w', encoding='utf-8') as f:
    json.dump({'ui_skin': 'plain', 'ui_appearance': 'light'}, f)
os.environ['ABG_BASE'] = TMP
sys.modules.pop('settings_gui', None)
import settings_gui as sg  # noqa: E402
import skins  # noqa: E402

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def labels(body):
    return [w for w in sg.walk(body) if isinstance(w, tk.Label)]


def texts(body):
    return [w.cget('text') for w in labels(body)]


def disk():
    with open(os.path.join(TMP, 'config.json'), encoding='utf-8') as f:
        return json.load(f)


def main():
    sg.enable_dpi_awareness()
    root = tk.Tk()
    root.attributes('-alpha', 0.0)
    app = sg.App(root, probe=True)
    root.update()
    logs = []
    orig_note = app.note
    app.note = lambda m: (logs.append(m), orig_note(m))[1]
    try:
        print('[1] 三套内置配色：共用骨架，只换 token')
        ids = [p['id'] for p in skins.BUILTIN]
        check(ids == ['plain', 'warm', 'blue'], '内置配色 = 默认/暖灰/冷蓝：%r' % ids)
        base = skins.BUILTIN[0]
        for p in skins.BUILTIN[1:]:
            check(p['metrics'] == base['metrics'] and p['radius'] == base['radius'],
                  '%s 的 metrics/radius 与默认一致' % p['id'])
        t_default = skins.get('plain').tokens('light')
        t_warm = skins.get('warm').tokens('light')
        t_blue = skins.get('blue').tokens('light')
        check(t_warm['on'] != t_default['on'] and t_blue['on'] != t_default['on'],
              '三套配色强调色不同：%s / %s / %s'
              % (t_default['on'], t_warm['on'], t_blue['on']))
        check(set(t_default) == set(t_warm) == set(t_blue),
              '三套 token 集合一致（无缺项）')
        check(all(len(v) == 7 and v.startswith('#') for t in (t_default, t_warm, t_blue)
                  for v in t.values()), '合成后全是不透明 #RRGGBB')

        print('[2] 设置页配色行 / 明暗落盘 / 老皮肤 id 回落')
        app.probe = False
        app.toggle_pane()
        root.update()
        t = texts(app.set_inner)
        check('配色' in t and '默认' in t and '暖灰' in t and '冷蓝' in t,
              '设置页外观组有配色三选')
        check('从文件安装皮肤…' not in t and '安装皮肤…' not in t,
              '皮肤安装入口已删')
        check('皮肤' not in ''.join(t) or '插件状态点' in t,
              '外观组不再列第三方皮肤')
        # 切到冷蓝：解析/偏好/落盘一致
        blue_lbl = [w for w in labels(app.set_inner)
                    if w.cget('text') == '冷蓝'][0]
        blue_lbl.event_generate('<ButtonRelease-1>')
        root.update()
        check(app.skin.id == 'blue' and disk().get('ui_skin') == 'blue',
              '点冷蓝：配色切换 + 落盘一致')
        # 明暗两档（v2.19.5 砍掉「跟随系统」）
        dark_lbl = [w for w in labels(app.set_inner)
                    if w.cget('text') == '深色'][0]
        dark_lbl.event_generate('<ButtonRelease-1>')
        root.update()
        check(app.theme == 'dark' and app.appearance_pref == 'dark'
              and disk().get('ui_appearance') == 'dark',
              '点深色：解析+偏好+落盘一致')
        check('跟随系统' not in t, '明暗分段只剩浅/深两档')
        app.toggle_pane()
        root.update()

        print('[3] 老皮肤 id 回落默认并写回一次')
        tmp2 = tempfile.mkdtemp(prefix='abg_skin_old_')
        for name in ('icon-light.ico', 'icon-dark.ico'):
            src = os.path.join(ROOT, 'app', name)
            if os.path.isfile(src):
                shutil.copy(src, os.path.join(tmp2, name))
        old_cfg = os.path.join(tmp2, 'config.json')
        with open(old_cfg, 'w', encoding='utf-8') as f:
            json.dump({'ui_skin': 'liquid-glass', 'ui_appearance': 'light'}, f)
        old_env = os.environ['ABG_BASE']
        os.environ['ABG_BASE'] = tmp2
        for _m in _RESET:
            sys.modules.pop(_m, None)
        sg2 = __import__('settings_gui')
        root2 = tk.Tk()
        root2.attributes('-alpha', 0.0)
        app2 = sg2.App(root2, probe=False)
        root2.update()
        check(app2.skin.id == 'plain', '老皮肤 id 回退默认：%r' % app2.skin)
        with open(old_cfg, encoding='utf-8') as f:
            check(json.load(f).get('ui_skin') == 'plain',
                  '回落结果写回 config.json（ui_skin=plain）')
        root2.destroy()
        os.environ['ABG_BASE'] = old_env
        for _m in _RESET:
            sys.modules.pop(_m, None)
        shutil.rmtree(tmp2, ignore_errors=True)

        print('[4] 高 DPI 下任意配色面板不越界')
        for pid in ('plain', 'warm', 'blue'):
            app.set_skin(pid)
            root.update()
            for dpi in (96, 144, 192, 240):
                app.apply_dpi(dpi)
                root.update()
                lx, ly, sw_, sh_ = sg.work_area()
                x, y = app.root.winfo_rootx(), app.root.winfo_rooty()
                w, h = app.root.winfo_width(), app.root.winfo_height()
                check(x >= lx and x + w <= lx + sw_ and y + h <= ly + sh_,
                      '%s dpi=%d 面板在工作区内 (%d,%d %dx%d)'
                      % (pid, dpi, x, y, w, h))
        app.apply_dpi(96)
        root.update()
    finally:
        app.note = orig_note
        root.destroy()
    shutil.rmtree(TMP, ignore_errors=True)
    print('')
    if FAILS:
        print('FAILED %d：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
