# -*- coding: utf-8 -*-
"""面板运行环境常量：运行目录、配置文件/状态文件路径、版本号、窗口尺寸档位。

拆出来的原因（v2.13.0 审查项 ⑨）：settings_gui.py 长期 5000 行，把"路径解析 +
Windows 探测 + 配置读写 + 自绘控件 + 窗口逻辑"堆在一个文件里，改任何一处都要
先在 5000 行里找位置。这个模块只有常量、没有逻辑，谁都能安全 import。

v2.19.0 双模式（管理员 / 普通用户）：
  - INSTALL_BASE = 程序本体所在目录（图标 / 内置配色 / 文档等只读资源）；
  - DATA_DIR     = 可写数据目录。管理员模式 = INSTALL_BASE（与旧版逐字一致），
                   普通用户模式 = %LOCALAPPDATA%\\WBOX（WBOX_USER_DIR 可覆盖）；
  - BASE 保留旧语义给「写数据」的调用方，等于 DATA_DIR——这样 guard_core /
    panel_state 的配置、日志、pid、stop、插件状态天然按模式隔离；
  - 只读资源请显式用 INSTALL_BASE，别再从 BASE 找图标 / 插件代码；
  - 插件代码在 INSTALL_BASE\plugins（管理员安装、普通用户只读加载），
    插件运行期状态 plugins_state.json 仍在 DATA_DIR，按模式隔离。

ABG_BASE 只在管理员模式生效：普通用户模式不能被环境变量指到安装目录去写配置。
"""
import os
import sys

import core_defaults
import plugin_host
import runtime_mode

# ---- 运行目录与文件路径 ----
def _resolve_install_base():
    if os.environ.get('ABG_BASE'):
        base = os.path.abspath(os.environ['ABG_BASE'])
    elif getattr(sys, 'frozen', False):
        base = os.path.dirname(os.path.abspath(sys.executable))
    else:
        base = os.path.dirname(os.path.abspath(__file__))
        # 源码调试时 src/ 里没有配置，按 src -> 项目根 -> app/ 顺序找真正的运行目录，
        # 这样 --self-check / --layout-check 直接跑源码也能读到完整 config 与图标。
        _up = os.path.dirname(base)
        for _cand in (base, _up, os.path.join(_up, 'app')):
            if os.path.isfile(os.path.join(_cand, 'config.json')):
                base = _cand
                break
    return base


INSTALL_BASE = _resolve_install_base()
MODE = runtime_mode.get_mode()
IS_USER_MODE = MODE == runtime_mode.MODE_USER
DATA_DIR = runtime_mode.user_data_root() if IS_USER_MODE else INSTALL_BASE
BASE = DATA_DIR

CFG = os.path.join(DATA_DIR, 'config.json')
LOG = os.path.join(DATA_DIR, 'guard.log')
PID_FILE = os.path.join(DATA_DIR, 'guard.pid')
STOP_FILE = os.path.join(DATA_DIR, 'stop.flag')
SELFCHECK = os.path.join(DATA_DIR, 'settings_selfcheck.txt')
LAYOUTCHECK = os.path.join(DATA_DIR, 'layout_check.txt')
ICON_LIGHT = os.path.join(INSTALL_BASE, 'icon-light.ico')
ICON_DARK = os.path.join(INSTALL_BASE, 'icon-dark.ico')
TASK = 'WBOX'
VERSION = core_defaults.VERSION   # 单一来源在 core_defaults，此处 re-export 供面板与测试
# 插件目录与 plugins_state.json 的位置必须与守护**完全一致**（两边读同一份注册表、
# 同一份运行期状态），所以解析逻辑抽到 plugin_host.resolve_plugins_dir() 里，
# 这里只调用它，绝不各写一份（两份规则迟早会分叉，症状是"面板能看到插件、守护看不到"）。
# 插件代码是安装目录里的只读资源（管理员安装，普通用户只读加载）；运行期状态
# plugins_state.json 才按模式隔离。两边必须指向同一个注册表目录，否则会出现
# "面板能看到插件、守护看不到"。解析逻辑只保留在 plugin_host.resolve_plugins_dir。
PLUGINS_DIR = plugin_host.resolve_plugins_dir(INSTALL_BASE)
STATE_FILE = os.path.join(DATA_DIR, 'plugins_state.json')
# 系统命令一律用 SystemRoot\System32 下的绝对路径：面板可能以管理员身份运行，
# 裸名 tasklist / powershell 会按 PATH（含当前目录）解析，存在同目录劫持风险。
SYS32 = os.path.join(os.environ.get('SystemRoot', r'C:\Windows'), 'System32')
PS = os.path.join(SYS32, 'WindowsPowerShell', 'v1.0', 'powershell.exe')
TASKLIST = os.path.join(SYS32, 'tasklist.exe')


def ensure_data_dir():
    """普通用户模式首次运行时创建数据目录；失败返回错误文本（空=可用）。"""
    if not IS_USER_MODE:
        return ''
    try:
        os.makedirs(DATA_DIR, exist_ok=True)
        return ''
    except Exception as e:
        return '无法创建用户数据目录 %s：%r' % (DATA_DIR, e)


# ---- 窗口尺寸档位 ----
# v2.17.0：骨架只留默认一套，基准宽度就是 480（v2.10.0 起极简档的尺寸）。
# 曾经的 BASE_W=640 是玻璃档宽度，随骨架合并一起删掉了。
PLAIN_W = 480                # 基准窗口宽度（逻辑像素）
# 窗口大小三档（v2.12.0）。倍率乘在 DPI 缩放**之上**，px() 一处生效，
# 窗口宽高、字号、行高、图标、浮层全部等比走。小 = 1.00 即历史尺寸，
# 所以老配置不写 ui_size 时观感与升级前完全一致，默认就是「小」。
UI_SIZES = (('small', '小', 1.00), ('medium', '中', 1.15),
            ('large', '大', 1.30))
UI_SIZE_ZOOM = {key: zoom for key, _label, zoom in UI_SIZES}
DEFAULT_UI_SIZE = 'small'
