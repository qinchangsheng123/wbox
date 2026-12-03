# -*- coding: utf-8 -*-
"""插件状态点三档恢复（v2.21.0）离线回归。

盯着三件用户可见的事：

  1. 设置页「外观」组里重新有「插件状态点」一行三格（行内 / 角标 / 不显示），
     点完落盘 ui_plugin_dot 并留在设置页。
  2. 三档的绘制确实不同：行内档画行尾 Dot；角标档把点挂到图标右上角、
     不占行尾宽度且关闭态不挂；不显示档两处都不画。
  3. 坏值 / 缺键回落「行内」，老配置里残留的 ui_plugin_dot 直接生效。

用 probe=True + alpha 0 建面板：布局是真的，只是不显示。
临时 ABG_BASE，不碰生产配置。
"""
import json
import os
import shutil
import sys
import tempfile
import tkinter as tk

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, 'src'))

TMP = tempfile.mkdtemp(prefix='abg_dot_modes_')
PLUGINS = os.path.join(TMP, 'plugins')
CFG_PATH = os.path.join(TMP, 'config.json')
os.makedirs(PLUGINS)
for _name in ('icon-light.ico', 'icon-dark.ico'):
    _src = os.path.join(ROOT, 'app', _name)
    if os.path.isfile(_src):
        shutil.copy(_src, os.path.join(TMP, _name))

with open(CFG_PATH, 'w', encoding='utf-8') as f:
    json.dump({'ui_skin': 'plain', 'ui_appearance': 'light'}, f)

_pdir = os.path.join(PLUGINS, 'demo_dot')
os.makedirs(_pdir)
with open(os.path.join(_pdir, 'plugin.json'), 'w', encoding='utf-8') as f:
    json.dump({
        'id': 'demo_dot', 'name': '状态点示例', 'version': '1.2.3', 'api': 1,
        'icon': 'dot', 'order': 10, 'home': True,
        'toggle': ['demo_dot_enabled'], 'entry': 'plugin.py:Plugin',
        'publisher': 'WBOX', 'tip': '示例',
    }, f, ensure_ascii=False)
with open(os.path.join(_pdir, 'plugin.py'), 'w', encoding='utf-8') as f:
    f.write('# -*- coding: utf-8 -*-\n'
            'import plugin_api\n'
            '\n'
            '\n'
            'class Plugin(plugin_api.WBOXPlugin):\n'
            "    DEFAULT_CONFIG = {'demo_dot_enabled': False}\n")

os.environ['ABG_BASE'] = TMP
sys.modules.pop('settings_gui', None)
sys.modules.pop('panel_state', None)
import settings_gui as sg  # noqa: E402
import panel_state as ps  # noqa: E402

sg.enable_dpi_awareness()

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def disk():
    with open(CFG_PATH, encoding='utf-8') as f:
        return json.load(f)


def new_app():
    root = tk.Tk()
    root.attributes('-alpha', 0.0)
    app = sg.App(root, probe=True, dpi_override=96)
    root.update()
    app.probe = False        # 外观切换要真的落盘
    return root, app


def drop(root, _app):
    root.destroy()


def row_parts(app):
    """当前插件行的行尾 Dot 与图标 Glyph。"""
    row = app.plugin_gears[app.entries[0].id]
    kids = list(row.winfo_children())
    dots = [w for w in kids if isinstance(w, sg.Dot)]
    glyphs = [w for w in kids if isinstance(w, sg.Glyph)]
    return dots, glyphs[0]     # make_row 先建图标，最后建右箭头


def main():
    root, app = new_app()
    try:
        eid = app.entries[0].id

        print('[1] 缺 ui_plugin_dot：回落行内')
        check(ps.plugin_dot_from_cfg() == 'row',
              '配置缺键 → plugin_dot_from_cfg() = row')
        check(app.plugin_dot == 'row', '面板初始化走行内档')

        print('[2] 设置页「外观」有插件状态点三格，点「角标」生效并落盘')
        app.toggle_pane()
        root.update()
        labels = [w.cget('text') for w in sg.walk(app.set_inner)
                  if isinstance(w, tk.Label)]
        check('插件状态点' in labels,
              '设置页有「插件状态点」：%r' % [x for x in labels if '点' in x])
        for expected in ('行内', '角标', '不显示'):
            check(expected in labels, '三格里有「%s」' % expected)
        badge_cell = [w for w in sg.walk(app.set_inner)
                      if isinstance(w, tk.Label) and w.cget('text') == '角标'][0]
        badge_cell.event_generate('<ButtonRelease-1>')
        root.update()
        check(app.plugin_dot == 'badge' and app.pane == 'set',
              '点「角标」后档位生效且留在设置页')
        check(disk().get('ui_plugin_dot') == 'badge',
              'ui_plugin_dot=badge 已落盘')

        print('[3] 三档绘制：角标挂图标右上角、不占行尾；关闭态不挂')
        app.toggle_pane()          # 回到列表页，行控件才在 plugin_gears 里
        root.update()
        app.vars[eid].set(True)
        app.rebuild()
        root.update()
        dots, icon = row_parts(app)
        check(not dots and icon.badge is not None,
              'badge 档：行尾无 Dot（%d），图标有角标（%r）'
              % (len(dots), icon.badge))

        app.vars[eid].set(False)
        app.rebuild()
        root.update()
        _dots, icon = row_parts(app)
        check(icon.badge is None, 'badge 档关闭态不挂灰点')

        app.vars[eid].set(True)
        app.set_plugin_dot('row')
        root.update()
        dots, icon = row_parts(app)
        check(len(dots) == 1 and icon.badge is None,
              'row 档：行尾一枚 Dot（%d），图标无角标' % len(dots))

        app.set_plugin_dot('off')
        root.update()
        dots, icon = row_parts(app)
        check(not dots and icon.badge is None,
              'off 档：两处都不画（判定仍照跑）')
        check(disk().get('ui_plugin_dot') == 'off',
              'off 档已落盘')

        print('[4] 老配置残留生效；坏值回落行内')
        cfg = disk()
        cfg['ui_plugin_dot'] = 'badge'
        with open(CFG_PATH, 'w', encoding='utf-8') as f:
            json.dump(cfg, f, ensure_ascii=False)
        drop(root, app)
        root, app = new_app()
        check(app.plugin_dot == 'badge', '重开面板读到老配置的 badge')

        cfg = disk()
        cfg['ui_plugin_dot'] = 'weird'
        with open(CFG_PATH, 'w', encoding='utf-8') as f:
            json.dump(cfg, f, ensure_ascii=False)
        drop(root, app)
        root, app = new_app()
        check(app.plugin_dot == 'row', '坏值 weird 回落 row')
    finally:
        drop(root, app)
    shutil.rmtree(TMP, ignore_errors=True)
    print('')
    if FAILS:
        print('FAILED %d：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
