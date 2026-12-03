# -*- coding: utf-8 -*-
"""WBOX 设置面板（默认面板 + 内置配色，高 DPI 自适应）。

界面约定（2026-11-09 定版，2026-11-12 起改为插件驱动，v2.18.0 收成一套骨架）：
  1. 列表页**只**保留「名称 + 开关」的功能行，行数由插件注册表决定：
     有几个 home=true 的插件就有几行，删掉插件目录那一行就消失。
     无编号、无详情小字、无状态行。
  2. 鼠标悬停在名称上显示该功能简介（ToolTip，文案来自 manifest.tip）。
  3. 右上角「设置」二字是**唯一**的二级入口，点它同窗换页（不弹浮层）。
     守护启停、开机自启、收托盘、游戏结束提示、重扫、日志、诊断、配置、
     外观与配色全在那一页。行尾「›」箭头是第三级：行内展开该插件的设置。
     （v2.18.0 删掉了「点字标弹浏览器式菜单」那一套，约 900 行，生产不可达。）
  4. 三个开关切换即时写回 config.json，守护 2 秒内热加载，不用点保存。
  5. 外观走默认面板的配色表（src/skins.py）：`ui_skin` 选内置配色、
     `ui_appearance` 选明暗；老配置的 `ui_theme` 仍能读，升级不变脸。
     v2.23.0 起皮肤 = 整块面板，`.wbskin` 换色协议删除，三套配色共用骨架。

关键：
  - 创建任何 Tk 窗口前启用 Per-Monitor DPI Awareness V2，否则 Windows 会把
    整个窗口当位图拉伸（150% 缩放下文字发虚）。
  - 字体用「像素尺寸 + tk scaling = DPI/72」，DPI 变化时显式重设。
  - 控件全部用 tk 原生控件 + Canvas 自绘（开关、图标），不依赖 ttk 主题，
    这样纯黑主题下不会出现系统绘制的白底方块。
"""
import ctypes
import json
import os
import queue
import sys
import threading
import time
import tkinter as tk
import core_defaults
import guard_beat
import panel_env
import plugin_host
import plugin_package
import runtime_mode
import skins
import tray_icon
from tkinter import filedialog
from tkinter import font as tkfont
# 面板自带自绘确认框，messagebox 仅作为界面测试的打桩口保留。
from tkinter import messagebox  # noqa: F401

# ---------------- 拆分后的模块边界（v2.13.0 审查项 ⑨） ----------------
# 面板原来是一个 5000 行文件：配色/绘图/控件/Windows 探测/配置读写/窗口逻辑
# 全在里面。现在按"谁会被别人复用"切开，本文件只留窗口与交互：
#   panel_env    运行目录与文件路径常量
#   win_env      DPI / 工作区 / 权限 / 窗口图标 / powershell
#   panel_state  配置读写 + 插件注册表 + 守护状态（视图模型）
#   ui_gfx       配色映射 + Canvas 绘图原语（圆角、混色、缓动）
#   ui_widgets   Switch / Glyph / ToolTip 三个自绘控件
# 名字在这里原样再导一遍：App 的调用点一个不改，测试里的 settings_gui.xxx 照旧。
from panel_env import (BASE, CFG, DATA_DIR, ICON_DARK,
                       ICON_LIGHT, INSTALL_BASE, LAYOUTCHECK, LOG, PLAIN_W,
                       PLUGINS_DIR, SELFCHECK, STATE_FILE, STOP_FILE,
                       UI_SIZES, UI_SIZE_ZOOM, VERSION)
from ui_gfx import (THEMES, ease, legacy_colors, mix_hex, round_rect)
from ui_widgets import Dot, Glyph, Switch, ToolTip
from win_env import (can_write_config, dir_writable,
                     elevate_settings, enable_dpi_awareness as _dpi_awareness,
                     get_window_icons, is_admin,
                     open_user_settings, panel_single_instance,
                     set_window_icons, system_dpi, window_dpi, work_area,
                     win_hwnd)
from panel_state import (PLUGIN_DOT_MODES, autostart_detail,
                         autostart_state,
                         cfg_get_path,
                         cfg_set_path, effective_cfg, ensure_cfg_file,
                         guard_diagnostics,  # noqa: F401  测试按老名字取用
                         guard_snapshot,
                         guard_state, load_cfg, pick_family,
                         plugin_dot_from_cfg, plugin_entries,
                         plugin_switch_state,
                         plugin_switch_write, save_cfg, set_autostart,
                         # v2.18.0：面板不再自己显示这行状态文字（齿轮菜单退役），
                         # 保留导入是因为 test_guard_beat 按 settings_gui 的老名字取用。
                         short_guard_state, start_guard, ui_size_from_cfg,
                         walk, with_defaults)

# DPI 感知模式是**进程级**状态，真正设置在 win_env；这里保留一份镜像，
# 因为界面按它决定 1px 线怎么取整。enable_dpi_awareness() 负责同步两边。
DPI_MODE = 'unknown'
READONLY = False             # 配置目录不可写且无法提权时为 True：功能项全部置灰

# 守护快照的第一帧（后台线程还没采到时显示的东西）。
# 三行都写「读取中…」，running=None 让启停按钮画成不可点的「…」——
# 宁可显示"正在读"，也不能先画一个假的「启动守护」再跳成「停止守护」。
_SNAP_WAIT = {'running': None, 'state': '读取中…', 'events': '读取中…',
              'plugins': '读取中…', 'note': '', 'reason': '',
              'other_mode': False}


def enable_dpi_awareness():
    """必须在创建 Tk 窗口之前调用。返回实际生效的模式。"""
    global DPI_MODE
    DPI_MODE = _dpi_awareness()
    return DPI_MODE


# 主页面与设置页的**唯一**数据来源是插件注册表（plugins\*\plugin.json）。
# v1 的 FEATURES 常量（写死三个功能的名字/图标/简介）已删除：删掉一个插件目录，
# 面板就该少一行、不报错、不留空行，而不是继续显示一个点不动的幽灵功能。
def plugin_dot_state(entry, state=None, switch=None):
    """插件行状态点（v2.15.0）：返回 'ok' / 'off' / 'bad'，None = 不画。

    这是面板上唯一表达「这个插件能不能用」的地方（v2.18.0 删掉齿轮菜单后，
    原来那行「正常 · 已启用」的文字提示随之退役）。
    点的意义不是把开关再画一遍——开关是意愿，点是事实：
      - 加载期不是 ok：None。这类插件根本不进主页面（entries 只收 STATUS_OK），
        真被别的入口叫到也不该冒一个它自己都代表不了的色。
      - 运行期 degraded / error_count>0：'bad'。开关明明开着但守护在报错，
        这是两处唯一会不一致的时刻，也是这枚点真正值钱的地方。
      - 开关闭：'off'。放在 bad 之后判——一个关着但上次跑崩过的插件，
        打开后大概率还崩，用户先要知道这件事。
    """
    if entry.status != plugin_host.STATUS_OK:
        return None
    if isinstance(state, dict):
        errs = state.get('error_count')
        if isinstance(errs, bool) or not isinstance(errs, int):
            errs = 0
        if state.get('status') == plugin_host.STATUS_DEGRADED or errs > 0:
            return 'bad'
    if switch is False:
        return 'off'
    return 'ok'


def plugin_dot_color(colors, state):
    """状态点取色：只用已有色，不新增强调色。

    ok 用 inv（legacy 键名，对应皮肤 token `on`，和开关开态同色，说的是同一
    件事：在跑）；off 用 t4（够看见但不抢）；bad 用 danger——极简的铁律是
    danger 只给破坏性操作，这里破例给「运行异常」，因为它是数据状态而不是
    装饰，且版本号会同时提到 fg，不只靠颜色传达。
    """
    return {'ok': colors['inv'], 'off': colors['t4'],
            'bad': colors['danger']}.get(state)


def plugin_switch_lock(entry):
    """插件开关是否被当前运行模式锁住：返回 (locked, reason, 行内文案)。

    有的插件本身不需要管理员（照常 import、照常露一行），但开关落在管理员
    专属键上——小飞机 / 游戏加加联动就是这种形态：启动会走 runas，接管 RTSS、
    强制结束进程也都不是普通用户能做的。守护侧由 runtime_mode.apply_user_overlay
    强制成 False，面板这边必须同步置灰，否则会出现「开关显示开着、实际不执行」
    的假象。权限口径统一问 runtime_mode.setting_allowed，不在这里另写一份名单。
    """
    for path in getattr(entry, 'toggle', None) or ():
        allowed, why = runtime_mode.setting_allowed(path)
        if not allowed:
            label = ('普通用户模式不可用' if runtime_mode.is_user()
                     else '需管理员权限')
            return True, why, label
    return False, '', ''


def plugin_switch_value(entry, cfg):
    """插件开关的**运行期实际值**。

    普通模式下被管理员键锁住的插件显示 False：这正是守护 overlay 之后的值，
    开关说「现在到底会不会干活」，不是「配置文件里曾写过什么」。
    管理员模式（含未提权但意图为管理员）仍显示配置值，由 READONLY / 置灰
    说明为什么改不动，不擅自抹掉用户原先的意图。
    """
    value = plugin_switch_state(entry, cfg)
    locked, _why, _label = plugin_switch_lock(entry)
    if locked and runtime_mode.is_user():
        return False
    return value


def read_plugin_states():
    """读守护写的 plugins_state.json，返回 {id: 记录}。

    面板只读不写（这份文件是守护的产物，面板跟着写会把运行期异常状态覆盖掉）。
    文件不存在 / JSON 坏 / 结构不认识一律返回 {}：插件状态面板打不开是本末倒置。
    """
    try:
        with open(STATE_FILE, 'r', encoding='utf-8-sig') as f:
            data = json.load(f)
    except (OSError, ValueError):
        return {}
    records = data.get('plugins') if isinstance(data, dict) else None
    if not isinstance(records, list):
        return {}
    out = {}
    for rec in records:
        if isinstance(rec, dict) and isinstance(rec.get('id'), str) and rec['id']:
            out[rec['id']] = rec
    return out


# ---------------- 界面 ----------------

class App(object):
    def __init__(self, root, probe=False, dpi_override=None, async_snap=None):
        self.root = root
        self.probe = probe
        # v2.19.4：守护快照是否走后台线程。默认「非 probe 就走」——
        # 离线测试要的是确定性（同步取一次即可），在线面板要的是不卡 UI。
        # async_snap 只给测试用：probe=True（不建托盘、窗口 alpha 0）+ 真实异步路径。
        self._snap_async = (not probe) if async_snap is None else bool(async_snap)
        # 只读模式：config.json 写不进去（典型：装在 Program Files 且拒绝了 UAC）
        # 时三个功能开关、停止守护、重扫游戏库、开机自启全部置灰。
        self.readonly = bool(READONLY) and not probe
        # 插件管理（＋ / 垃圾桶）要写 plugins\\ 与数据目录（热重载标记），
        # 权限口径单独判：config.json 可写但 plugins\\ 被收紧时按钮也要置灰；
        # 普通用户模式 / 非管理员令牌一律不允许管理插件（技能表见 runtime_mode）。
        self.plugins_ro = self.readonly or not runtime_mode.feature_allowed(
            'plugin_manage') or not (
            dir_writable(DATA_DIR) and plugin_package.plugins_writable(PLUGINS_DIR))
        # v2.23.0：.wbskin 生态整块删除，配色是默认面板的内置选项，
        # 不再有「安装皮肤」这种需要按权限置灰的动作。
        self.log_fail = ''
        self._log_fail_notified = False
        self.dpi = int(dpi_override) if dpi_override else window_dpi(root.winfo_id())
        self._job = None
        self._dpi_lock = False
        # v2.19.5 起没有独立浮层：插件设置只走列表页行内展开，外观走右上角
        # 「设置」同窗换页。
        self.plugin_gears = {}
        self._setting_switches = {}
        self.tooltips = []
        self.switches = {}

        # 显示名与系统标识统一 WBOX（v2.11.0 全量改名：exe / 安装目录 /
        # 计划任务 / 注册表键 / 管道 / mutex / 备份目录）；旧 Wingman 安装
        # 由安装器 migrate_legacy 迁移，面板只认新标识。
        root.title('WBOX')
        # 窗口大小必须在 apply_scaling 之前定：px() 的倍率由它带进来，
        # 晚一步，第一版控件就按旧尺寸画出来，要等下一次 rebuild 才对齐。
        self.ui_size = ui_size_from_cfg()
        self.ui_zoom = UI_SIZE_ZOOM[self.ui_size]
        # v2.15.0 插件状态点的挂法（row / badge / off），与窗口大小同一层：
        # 都属于「纯展示偏好」，读不到就按默认「行内」画。
        # v2.20.0 曾写死行内，v2.21.0 恢复三档，老配置值继续生效。
        self.plugin_dot = plugin_dot_from_cfg()
        self.apply_scaling()

        self.family = pick_family(root)
        # 负号 = 像素尺寸。Tk 会缓存点数字体的像素度量，只改 tk scaling 时字号不变，
        # 所以这里由 resize_fonts() 按 DPI 显式重设，保证 150%/200% 下字也等比放大。
        self.f_title = tkfont.Font(root, family=self.family, weight='bold')
        self.f_head = tkfont.Font(root, family=self.family, weight='bold')
        # 行名用中等字重：设计稿 .nm 是 500，Tk 只有 400/700 两档，
        # 700 在小字号上比设计稿重一档，整屏看着发黑，所以行名走 400。
        self.f_row = tkfont.Font(root, family=self.family)
        self.f_body = tkfont.Font(root, family=self.family)
        self.f_small = tkfont.Font(root, family=self.family)
        self.f_wordmark = tkfont.Font(root, family=self.family, weight='bold')
        # 注册表必须在读配置之前建好：三段合并要用各插件的 DEFAULT_CONFIG，
        # 主页面行数也全靠它（顺序反了就会拿不到插件默认值）。
        self.entries_all = plugin_entries()
        self.runtime_state = read_plugin_states()
        # 主页面只显示「加载成功 + 作者声明 home」的插件；失败的插件不占主页面
        #（半成品功能开关比没有更糟）。它们仍然留在 entries_all 里，自检和
        # --self-check 能列出「加载失败」，只是界面上没有位置了。
        # v2.19.0：普通用户模式跳过的 requires_admin 插件仍要露一行——
        # 「需管理员，已跳过」是状态说明，不是加载失败，不能从界面消失。
        self.entries = [e for e in self.entries_all
                        if e.status in (plugin_host.STATUS_OK,
                                        plugin_host.STATUS_NEEDS_ADMIN)
                        and e.home]
        self.entries.sort(key=lambda e: (e.order, e.id))

        cfg = effective_cfg(entries=self.entries_all)
        # 配色与外观：resolve() 内部处理老配置（只有 ui_theme）的迁移，
        # 旧皮肤 id / 未知配色回退 plain，绝不让面板变成白板。
        self.skin, self.theme = skins.resolve(cfg, log=self.note)
        # 明暗只有浅/深两档（v2.19.5 砍掉「跟随系统」）。老配置里的
        # system 值回落到解析结果，下次落盘自动写成两档之一。
        pref = str(cfg.get('ui_appearance') or '').lower()
        self.appearance_pref = pref if pref in ('light', 'dark') else self.theme
        # 老配置写过已移除的皮肤 id（liquid-glass 等）会回退 plain；
        # 把解析结果写回一次，免得每次启动都走「不存在→回退」日志。
        if not self.readonly and not probe \
                and cfg.get('ui_skin') not in (None, self.skin.id):
            self.save_appearance()
        self.tok = self.skin.tokens(self.theme)
        self.colors = legacy_colors(self.tok, self.theme)
        # 只有默认面板一套骨架——方角直排 + 行内展开 + 同窗换页。
        # 三套内置配色共用同一 metrics/radius，只换 token；换风格将来靠
        # 整块换面板，不在这层做换色协议。
        self.pane = 'list'                # list / set 同窗两页
        self.inline_open = None           # 哪一行展开了内联设置
        self.inline_full = None           # 哪一行摊开了全部设置项
        self.board_full_h = 0             # 列表内容全高，溢出滚动的基准
        self.set_canvas = None            # 设置页的滚动容器（仅溢出时滚）
        self.set_inner = None
        # 设置页的守护状态行（状态值 / 进程事件 / 插件健康 + 启停按钮）。
        # 三个值每 2 秒刷新一次，所以控件引用要留住；None = 当前不在设置页。
        self.set_guard = None
        self._guard_want = None           # 'up' / 'down'：刚点完启停，等它生效
        self._guard_since = 0.0
        self.win_w_pref = PLAIN_W         # 最大化按钮会改它
        self.custom_chrome = False
        self._drag = None
        self._maximized = False
        self._normal_geo = None
        # 窗口顶边（屏幕坐标）。极简档展开一行会变高，窗口必须**向下长**：
        # 之前每次 place() 都按新高度重新居中，展开时整个窗口向上跳 280 px，
        # 点中的那一行跟着跑掉，看起来就像"点了没反应"。
        self._win_top = None
        self._tweens = {}
        self._dialog_win = None
        self._dialog_picks = []
        self.resize_fonts()

        # 开关状态一个插件一个：键就是插件 id，值是插件自己算出来的初始状态。
        # v2.19.0：普通模式下被管理员键锁住的插件显示运行期实际值 False。
        self.vars = {}
        for entry in self.entries:
            self.vars[entry.id] = tk.BooleanVar(
                root, value=plugin_switch_value(entry, cfg))
        _boot_on, self.boot_reason = (True, '') if probe else autostart_detail()
        self.boot_var = tk.BooleanVar(root, value=_boot_on)
        self.boot_initial = bool(self.boot_var.get())
        # 托盘两项是面板级偏好（不是插件键），默认关：收托盘/弹气泡都改变
        # 用户可见行为，opt-in 比 opt-out 安全。图标存在性不在此列（v2.11.2
        # 起常驻，见 apply_tray_pref）。设计稿 wbox-skins.html 设置页。
        self.tray_var = tk.BooleanVar(root, value=bool(cfg.get('start_in_tray')))
        self.notify_var = tk.BooleanVar(
            root, value=bool(cfg.get('notify_game_end')))
        self.tray = None
        self._close_without_tray = False
        self._last_session = ''

        # v2.19.4：守护快照改为后台线程采样 + 主线程读缓存。
        # 管道读在守护忙时最长等 400 ms（开机首启、刚点启停、守护正在扫进程），
        # 以前它直接跑在 UI 线程上：打开设置要同步读一次，之后每 2 秒再读一次，
        # 表现为「点设置顿一下、页面开着时还隔两秒卡一下」。UI 线程永远不碰管道。
        self._snap = None
        self._snap_seq = 0
        self._snap_applied = -1
        self._snap_lock = threading.Lock()
        self._snap_wake = threading.Event()
        self._snap_stop = threading.Event()
        self._snap_thread = None
        self._tray_last = 0.0

        self.main = tk.Frame(root, bg=self.colors['bg'],
                             padx=self.px(self.pad_x()), pady=self.px(self.pad_y()))
        self.main.pack(fill='both', expand=True)
        self.apply_chrome()
        self.apply_icon(root)
        self.build_main()

        root.minsize(self.px(430), self.px(200))
        root.resizable(False, False)
        root.bind('<Configure>', self.on_configure)
        self.place()

        if not probe:
            self.apply_tray_pref()
        self._snap_start()          # 先起采样线程，第一帧快照在用户点设置前就绪
        if not probe:
            self.refresh()
        # <Destroy> 会沿父链冒泡：rebuild() 销毁任意子控件都会触发这里。
        # 只在根窗口自己销毁（面板退出）时才摘托盘，否则每次换肤/改 DPI/
        # 缩放都误杀托盘线程；stop() 若卡在右键菜单里超时，旧图标残留，
        # 重建再挂一枚就是「托盘多个 W」的另一成因。
        root.bind('<Destroy>',
                  lambda e: (self._snap_shutdown(), self._tray_shutdown())
                  if e.widget is root else None,
                  add='+')

    # ---- 尺寸 ----
    def pad_x(self):
        # v2.8.0 起主容器不再留边：标题栏与列表各自带内边距（设计稿的
        # 28/8 与 8/6 是两层，交给一处算会把两档皮肤的间距搅在一起）。
        return 0

    def pad_y(self):
        return 0

    def px(self, value):
        return max(1, int(round(value * self.scale)))

    def apply_scaling(self):
        # 两个倍率相乘：系统 DPI × 用户选的窗口大小。tk scaling 只跟 DPI 走，
        # 不乘窗口大小——所有字号都是像素负值（-px(n)），已经由 px() 放大过；
        # 再乘一次 tk scaling 会让 Tk 内部按点计的默认度量二次放大。
        self.scale = self.dpi / 96.0 * getattr(self, 'ui_zoom', 1.0)
        self.root.tk.call('tk', 'scaling', self.dpi / 72.0)

    def resize_fonts(self):
        # 字号基准来自皮肤 metrics.font（默认 13），标题与辅助字按它派生，
        # 不让每套皮肤各写一套固定像素。
        skin = getattr(self, 'skin', None)
        base = skin.metrics.get('font', 13) if skin is not None else 13
        # 字标单独一档 15：它要压得住整屏，跟着正文字号等比放大会头重脚轻。
        word = 15
        # 辅助字只比正文小 1/2 px：v2.9.0 的 -2/-3 派生把「设置」等入口
        # 压到 10px，用户实测偏小。
        for f, size_px in ((self.f_title, int(round(base * 1.5))),
                           (self.f_head, base),
                           (self.f_row, base),
                           (self.f_body, max(10, base - 1)),
                           (self.f_small, max(9, base - 2)),
                           (self.f_wordmark, word)):
            try:
                f.configure(size=-self.px(size_px))     # 负数 = 像素
            except Exception:
                pass

    def relayout(self):
        """新版没有需要按窗口宽度换行的静态文本，保留接口给 apply_dpi。"""
        return

    def note(self, msg):
        """皮肤回退这类"用户可能想知道、但不该被弹框打断"的事件，只写日志。"""
        self.log_line('skin', msg)

    def log_line(self, tag, msg):
        try:
            with open(LOG, 'a', encoding='utf-8') as f:
                f.write('%s [%s] %s\n' % (
                    time.strftime('%Y-%m-%d %H:%M:%S'), tag, msg))
            return
        except Exception as e:
            # v2.19.0：日志写不进去不能静默——设置页「运行环境」常驻显示，
            # 首次失败再弹一次人话提示，原始异常只进内存/后续可用日志。
            self.log_fail = str(e)
            try:
                lbl = getattr(self, 'log_state_lbl', None)
                if lbl is not None and lbl.winfo_exists():
                    lbl.configure(text='写入失败')
            except Exception:
                pass
            if not self.probe and not self._log_fail_notified:
                self._log_fail_notified = True

                def _tell():
                    try:
                        self._error(
                            '日志无法写入',
                            '面板写不了日志文件：%s\n\n'
                            '功能和设置仍可使用，但排障信息会缺失。'
                            '可以检查数据目录权限，或换到管理员模式。'
                            % DATA_DIR)
                    except Exception:
                        pass
                try:
                    self.root.after(300, _tell)
                except Exception:
                    pass

    def dbg(self, msg):
        """开发期定位用：设了 ABG_DBG 才写日志，正常使用零开销。"""
        if not os.environ.get('ABG_DBG'):
            return
        try:
            with open(os.path.join(BASE, 'gui_debug.log'), 'a', encoding='utf-8') as f:
                f.write('%s dpi=%s scale=%.3f win=%dx%d %s\n' % (
                    __import__('time').strftime('%H:%M:%S'), self.dpi, self.scale,
                    self.root.winfo_width(), self.root.winfo_height(), msg))
        except Exception:
            pass

    def place(self):
        lx, ly, sw, sh = work_area()
        self.dbg('place start area=%d,%d,%d,%d mode=%s sdpi=%d wdpi=%d' % (
            lx, ly, sw, sh, DPI_MODE, system_dpi(), window_dpi(self.root.winfo_id())))
        w = self.content_width()
        cur_y = self._win_top if self._win_top is not None else ly
        self.root.geometry('%dx100+%d+%d' % (w, lx + max(0, (sw - w) // 2),
                                            cur_y))
        self.root.update_idletasks()
        self.relayout()
        self.root.update_idletasks()
        # 高度完全由内容决定：标题栏 + 列表（+ 极简档展开的设置块）。
        # 量之前先把容器恢复成全高，否则上一次溢出裁剪后的高度会骗过 reqheight。
        bd = getattr(self, 'board', None)
        if bd is not None and bd.winfo_exists() and self.board_full_h:
            bd.configure(height=self.board_full_h)
        if (self.set_canvas is not None and self.set_canvas.winfo_exists()
                and self.set_inner is not None):
            self.set_canvas.configure(height=self.set_inner.winfo_reqheight())
        self.root.update_idletasks()
        need = self.root.winfo_reqheight()
        if getattr(self, '_maximized', False):
            h, x, y = sh, lx, ly
            self._win_top = None
        else:
            h = min(need, sh - self.px(40))
            x = lx + max(0, (sw - w) // 2)
            if self._win_top is None:
                y = ly + max(0, (sh - h) // 2)
            else:
                # 顶边钉住：展开/收起只改高度，不重新居中。
                # 下面装不下时才上移，仍不越过工作区顶。
                y = max(ly, min(self._win_top,
                                ly + max(0, sh - h - self.px(8))))
            self._win_top = y
        self.root.geometry('%dx%d+%d+%d' % (w, h, x, y))
        self.root.update_idletasks()
        self.apply_window_region()
        self._fit_overflow(need, h)
        self.dbg('place end w=%d h=%d need=%d' % (w, h, need))

    def _fit_overflow(self, need, h):
        """内容比窗口高时滚轮滚，不硬截（屏幕高度是硬上限，设计稿的
        「高度随内容」只在不超屏时成立）。列表与极简设置页各走自己的容器。"""
        over = max(0, need - h)
        bd = getattr(self, 'board', None)
        if bd is not None and bd.winfo_exists() and self.board_full_h:
            bd.configure(height=max(self.px(60), self.board_full_h - over))
            bd.configure(scrollregion=(0, 0, bd.winfo_reqwidth(),
                                       self.board_full_h))
            self._bind_wheel(bd, bd)
        cv, inner = self.set_canvas, self.set_inner
        if cv is not None and cv.winfo_exists() and inner is not None:
            cw = max(1, cv.winfo_width())
            cv.itemconfigure(self._set_window_id, width=cw)
            cv.configure(scrollregion=(0, 0, cw, inner.winfo_reqheight()))
            self._bind_wheel(cv, inner)

    def apply_dpi(self, dpi):
        self.dpi = int(dpi)
        self.apply_scaling()
        self.resize_fonts()
        self.root.minsize(self.px(430), self.px(200))
        self.rebuild()

    def on_configure(self, ev):
        if ev.widget is not self.root:
            return
        if self._job:
            try:
                self.root.after_cancel(self._job)
            except Exception:
                pass
        self._job = self.root.after(180, self._after_resize)

    def _after_resize(self):
        self._job = None
        self.relayout()
        if self.probe or self._dpi_lock:
            return
        try:
            new = window_dpi(self.root.winfo_id())
        except Exception:
            return
        self.dbg('after_resize wdpi=%d' % new)
        if new != self.dpi:
            self._dpi_lock = True
            try:
                self.apply_dpi(new)
            finally:
                self._dpi_lock = False
            self.dbg('apply_dpi -> %d' % new)

    # ---- 主题 / 图标 ----
    def apply_icon(self, win):
        p = ICON_DARK if self.theme == 'dark' else ICON_LIGHT
        if os.path.isfile(p):
            try:
                win.iconbitmap(p)
            except Exception:
                pass
        # wm_frame() 要等窗口被 map 之后才有值；补两次延迟，确保系统标题栏
        # 与任务管理器用的大小图标都落在顶层 frame 上，而不是客户区子窗口。
        def refresh(w=win):
            self.apply_titlebar(w)
            set_window_icons(w, ICON_DARK if self.theme == 'dark' else ICON_LIGHT)

        try:
            win.after(60, refresh)
            win.after(260, refresh)
        except Exception:
            pass

    def apply_titlebar(self, win):
        """Windows 系统标题栏跟随主题：纯黑主题启用 DWM 沉浸式深色模式。

        系统标题栏不能直接用 Tk 改色，用 DWMWA_USE_IMMERSIVE_DARK_MODE（新系统
        20 / 旧系统 19）切到深色；失败就保留系统默认，不影响功能。
        """
        try:
            frame = win.wm_frame()
            hwnd = int(frame, 16) if frame else win.winfo_id()
            f = ctypes.windll.dwmapi.DwmSetWindowAttribute
            f.argtypes = [ctypes.c_void_p, ctypes.c_uint32,
                          ctypes.POINTER(ctypes.c_int), ctypes.c_uint32]
            f.restype = ctypes.c_long
            val = ctypes.c_int(1 if self.theme == 'dark' else 0)
            for attr in (20, 19):
                f(ctypes.c_void_p(hwnd), attr, ctypes.byref(val), 4)
            # 切换后强制重画非客户区，否则部分系统上标题栏要等一次 resize 才刷新
            u = ctypes.windll.user32
            u.RedrawWindow.argtypes = [ctypes.c_void_p, ctypes.c_void_p,
                                       ctypes.c_void_p, ctypes.c_uint32]
            u.RedrawWindow(ctypes.c_void_p(hwnd), None, None,
                           0x0001 | 0x0400 | 0x0100)   # INVALIDATE|FRAME|UPDATENOW
        except Exception:
            pass

    def save_appearance(self):
        """外观单独落盘。

        不放进 save_features：用户拨一个功能开关时，配置里不该多出 ui_skin /
        ui_appearance 两条改动——那是切换外观的副作用，会让「只改了这一项」
        的断言（以及用户对比配置 diff 时的判断）失真。
        """
        if self.readonly:
            return
        try:
            cfg = load_cfg()
            cfg['ui_skin'] = self.skin.id
            cfg['ui_appearance'] = self.appearance_pref
            cfg['ui_size'] = self.ui_size    # v2.12.0：小 / 中 / 大
            cfg['ui_plugin_dot'] = self.plugin_dot   # v2.15.0：row / badge / off
            save_cfg(cfg)
        except Exception:
            self.note('外观未能保存到 config.json')

    def apply_skin(self, skin, appearance=None, persist=True):
        """换皮肤 / 换明暗的唯一入口。

        每次都重建控件：Tk 控件一旦创建就记住自己的 bg，改配色只改
        Frame 那一层会留下旧色的方块（历史坑）。重建一次的成本是几十毫秒，
        用户点一下皮肤能接受。persist=False 供 layout-check 这类
        「只换骨架不落盘」的自检路径用。
        """
        self.skin = skin
        if appearance in ('light', 'dark'):
            self.appearance_pref = appearance
            self.theme = appearance
        self.tok = skin.tokens(self.theme)
        self.colors = legacy_colors(self.tok, self.theme)
        # 换皮肤只换颜色与尺寸，不换骨架：v2.17.0 起只有默认一套。
        # 留一条不变式——窗口宽度基准始终是 PLAIN_W，皮肤改不了。
        self.win_w_pref = PLAIN_W
        # 换明暗/换皮肤时留在原页：用户在「设置」里点「深色」，
        # 结果被弹回列表页，等于这一下白点了。
        self.resize_fonts()
        # 只读模式下外观只在本进程内生效，不弹"需要管理员权限"打断切换
        if persist:
            self.save_appearance()
        self.apply_icon(self.root)
        self.apply_tray_pref()
        self.rebuild()

    def set_theme(self, name):
        """兼容旧调用：只换明暗，皮肤不变。"""
        if name not in ('light', 'dark') or name == self.appearance_pref:
            return
        self.apply_skin(self.skin, name)

    def set_skin(self, skin_id):
        """切换默认面板的内置配色（v2.23.0：不再有外部皮肤）。"""
        if skin_id == self.skin.id:
            return
        skin = skins.get(skin_id)
        if skin is None:
            self.note('配色 %s 不存在，忽略切换' % skin_id)
            return
        self.apply_skin(skin, self.appearance_pref)

    def set_ui_size(self, key, persist=True):
        """窗口大小三档。px() 的结果已经烘进每个控件的像素尺寸里，换倍率
        只能整屏重建（和换皮肤同一套路径），不能指望 configure 追得上。

        persist=False 只给 layout-check 用：自检要量三档，不能顺手把
        用户选的大小改掉、更不能往生产 config.json 里写。
        """
        if key not in UI_SIZE_ZOOM or key == self.ui_size:
            return
        self.ui_size = key
        self.ui_zoom = UI_SIZE_ZOOM[key]
        self.apply_scaling()
        self.resize_fonts()
        try:
            self.root.minsize(self.px(430), self.px(200))
        except Exception:
            pass
        # 只读模式下只在本进程内生效（save_appearance 内部已判 readonly）
        if persist:
            self.save_appearance()
        self.rebuild()

    def set_plugin_dot(self, key, persist=True):
        """插件状态点三档：行内 / 角标 / 不显示。

        只换绘制位置、不动布局骨架，但控件是整块重建出来的（和换皮肤同一条
        路径），所以仍走 rebuild()。persist=False 只给自检用：自检要量三档，
        不能顺手改掉用户的选择。
        """
        if key not in PLUGIN_DOT_MODES or key == self.plugin_dot:
            return
        self.plugin_dot = key
        if persist:
            self.save_appearance()
        self.rebuild()

    def rebuild(self):
        """切主题 / 改 DPI 时按新令牌重建所有控件，避免残留旧配色的方块。"""
        self.hide_tips()
        try:
            self.root.configure(bg=self.colors['bg'])
            self.main.configure(bg=self.colors['bg'],
                                padx=self.px(self.pad_x()),
                                pady=self.px(self.pad_y()))
        except Exception:
            pass
        for w in list(self.main.winfo_children()):
            w.destroy()
        self.tooltips = []
        self.switches = {}
        self.build_main()
        self.place()
        self.relayout()

    def hide_tips(self):
        for t in self.tooltips:
            t.hide()
        self.tooltips = []

    # ---- 动效：单 after 链插值（设计稿时长 + 唯一曲线） ----
    def anim_ms(self, ms):
        """过渡时长。默认骨架零动画：一律返回 0，所有 tween 同步跳终态。

        v2.17.0 之前这里还有一道 `glass` 闸（只有玻璃档才动），骨架合并后
        没有"哪档该动"的区分了；默认就是最省的零动画。调用点全部保留
        （tween / 开关），将来要加回动效只改这一处返回值。
        """
        return 0

    def cancel_tween(self, key):
        job = self._tweens.pop(key, None)
        if job is not None:
            try:
                self.root.after_cancel(job)
            except Exception:
                pass

    def tween(self, key, ms, step, done=None):
        """step(p) 收 eased 进度。同 key 重开先 cancel 旧链：hover 进出交替、
        开关连点都不会留两条链抢同一个控件。"""
        self.cancel_tween(key)
        if ms <= 0:
            step(1.0)
            if done:
                done()
            return
        t0 = time.monotonic()

        def tick():
            p = (time.monotonic() - t0) * 1000.0 / ms
            if p >= 1.0:
                self._tweens.pop(key, None)
                step(1.0)
                if done:
                    done()
                return
            step(ease(p))
            self._tweens[key] = self.root.after(16, tick)
        tick()

    # ---- 通用控件 ----
    # v1.2.0 起界面只剩「自绘按钮 + 行内控件」，旧版 tk.Button 工厂已删除：
    # 三类交互全部由 Glyph / Switch / 行控件承接，避免两套控件风格并存。
    def sep(self, master, pady=0):
        tk.Frame(master, height=1, bg=self.colors['line']).pack(
            fill='x', pady=pady)

    def hover(self, widgets, on, base=None, press=False):
        base = base or self.colors['bg']
        target = self.colors['press'] if press else (
            self.colors['hover'] if on else base)
        ms = self.anim_ms(120 if press else 160)
        key = ('hover', id(widgets[0]))
        if ms <= 0:
            self.cancel_tween(key)
            self._paint_bg(widgets, target)
            return
        cur = self._bg_of(widgets[0]) or base
        self.tween(key, ms,
                   lambda p: self._paint_bg(widgets, mix_hex(cur, target, p)))

    def _bg_of(self, w):
        try:
            return w.cget('bg')
        except Exception:
            return None

    def _paint_bg(self, widgets, color):
        for w in widgets:
            if isinstance(w, (Switch, Glyph)):
                w.set_bg(color)
            else:
                try:
                    w.configure(bg=color)
                except Exception:
                    pass

    def content_width(self):
        """客户区宽度（像素）：基准 640 逻辑像素，屏幕窄了才收。"""
        _, _, sw, _ = work_area()
        if getattr(self, '_maximized', False):
            return sw
        want = int(round(self.win_w_pref * self.scale))
        return min(want, max(self.px(320), sw - self.px(30)))

    def apply_chrome(self):
        """把系统标题栏换掉，整行交给自绘。

        方案 4 要求「字标 + 加号 + 窗口控制」同处一行 48px，系统标题栏做不到。
        overrideredirect 之后系统不再给标题栏、圆角、阴影，代价自己补：
          * 圆角 = SetWindowRgn(CreateRoundRectRgn)，半径取皮肤 radius.window
            （极简档半径 0，一次 API 都不调，保持"方角零开销"）
          * 任务栏 = WS_EX_APPWINDOW，否则 overrideredirect 窗口最小化等于消失；
            wrapper 诞生于 map，风格位要在 <Map> 钩子里重补（apply_appwindow）
          * 拖动 = 标题栏上跟鼠标，窗口尺寸由内容定，没有可缩放的余地
        阴影不做：DWM 只给带 frame 的窗口投影，硬要就得拦 WndProc，
        收益一个像素级观感、代价是整条窗口消息链，不划算。
        """
        if self.skin.chrome != 'custom':
            return
        try:
            self.root.overrideredirect(True)
        except Exception:
            return
        self.custom_chrome = True
        self.apply_appwindow()
        self.root.bind('<Map>', lambda e: self.apply_appwindow(refresh=True),
                       add='+')

    def apply_appwindow(self, refresh=False):
        """任务栏按钮：overrideredirect 的 wrapper 在 map 时才被 Tk 创建并带上
        WS_EX_TOOLWINDOW（init 时 wm_frame() 落回客户区子窗口，风格位加错对象），
        所以 <Map> 之后必须对 wrapper 重补：清 TOOLWINDOW、加 APPWINDOW。
        可见路径实测（probe_tb_deploy）：shell 在 wrapper 首次 show 时就按
        TOOLWINDOW 缓存了排除决定，Map 里改位 + FRAMECHANGED 不够，必须
        hide/show 刷新一次才出按钮；alpha=0 探针路径改位即够（hook_bits 截图），
        两条路径都覆盖才稳。withdraw/deiconify 会清键盘焦点（焦点 None 时 Tk
        丢弃键事件），刷新前记住焦点、刷新后 focus_force 回填——focus_set 在
        非前景进程不生效，force 才落得住（bisect 实测）。
        iconic 时不刷新，等下次 show 自然重判，避免把最小化按钮刷没。"""
        try:
            u = ctypes.windll.user32
            hwnd = win_hwnd(self.root)
            u.GetWindowLongW.restype = ctypes.c_long
            ex = u.GetWindowLongW(ctypes.c_void_p(hwnd), -20)      # GWL_EXSTYLE
            want = (ex | 0x00040000) & ~0x00000080   # +APPWINDOW -TOOLWINDOW
            if want == ex:
                return
            u.SetWindowLongW(ctypes.c_void_p(hwnd), -20, ctypes.c_long(want))
            u.SetWindowPos(ctypes.c_void_p(hwnd), None, 0, 0, 0, 0,
                           0x0001 | 0x0002 | 0x0004 | 0x0010 | 0x0020)
            if refresh and self.root.state() == 'normal':
                try:
                    focus = self.root.focus_get()
                except Exception:
                    focus = None
                self.root.withdraw()
                self.root.deiconify()
                try:
                    (focus if focus is not None else self.root).focus_force()
                except Exception:
                    pass
        except Exception:
            pass

    def apply_window_region(self):
        """圆角窗口：Tk 只能画方形窗口，圆角靠 Windows 区域裁。"""
        try:
            u = ctypes.windll.user32
            g = ctypes.windll.gdi32
            hwnd = win_hwnd(self.root)
            r = int(round(float(self.skin.radius.get('window') or 0) * self.scale))
            if r <= 0:
                u.SetWindowRgn(ctypes.c_void_p(hwnd), None, True)
                return
            w, h = self.root.winfo_width(), self.root.winfo_height()
            if w < 2 or h < 2:
                return
            rgn = g.CreateRoundRectRgn(0, 0, w + 1, h + 1, r * 2, r * 2)
            u.SetWindowRgn(ctypes.c_void_p(hwnd), ctypes.c_void_p(rgn), True)
        except Exception:
            pass

    def _drag_start(self, ev):
        self._drag = (ev.x_root - self.root.winfo_x(),
                      ev.y_root - self.root.winfo_y())

    def _drag_move(self, ev):
        d = getattr(self, '_drag', None)
        if not d:
            return
        self.root.geometry('+%d+%d' % (ev.x_root - d[0], ev.y_root - d[1]))

    def on_close(self):
        if bool(self.tray_var.get()):
            if self.tray is None or not self.tray.active:
                # 勾了「收进托盘」但图标不在：先补一次。补不上就不隐藏——
                # 窗口一收，用户既没有窗口也没有托盘图标，只能当程序丢了。
                self.apply_tray_pref()
            if self.tray is not None and self.tray.active:
                self.root.withdraw()
                return
            if not self._close_without_tray:
                self._close_without_tray = True
                self.log_line('tray', '托盘不可用，已保持面板可见；'
                                      '再点一次关闭将退出面板')
                return
        self.root.destroy()

    def on_min(self):
        """最小化：overrideredirect 窗口 iconify() 无效，先装回系统外壳再最小化，
        重新映射后把自绘外壳装回去。"""
        if not self.custom_chrome:
            self.root.iconify()
            return
        self.root.overrideredirect(False)
        self.root.iconify()
        self.root.after(100, self._restore_chrome)

    def on_max(self):
        """最大化 = 铺满工作区（留任务栏，不是全屏）；再点还原最大化前的尺寸位置。"""
        lx, ly, sw, sh = work_area()
        if getattr(self, '_maximized', False):
            self._maximized = False
            self.rebuild()
            geo = getattr(self, '_normal_geo', None)
            if geo:
                try:
                    self.root.geometry(geo)
                    self.root.update_idletasks()
                    self.apply_window_region()
                    hh = int(geo.split('+')[0].split('x')[1])
                    self._fit_overflow(self.root.winfo_reqheight(), hh)
                    # 还原后顶边要跟着几何走，否则下一次展开会跳到居中位置
                    self._win_top = int(geo.rsplit('+', 1)[1])
                except Exception:
                    pass
            kind = 'max'
        else:
            self._normal_geo = self.root.geometry()
            self._maximized = True
            self.rebuild()
            kind = 'restore'
        g = getattr(self, 'max_wrap', None)
        if g is not None and getattr(g, 'glyph', None) is not None:
            g.glyph.kind = kind
            g.glyph.draw()

    def _restore_chrome(self):
        if not self.custom_chrome:
            return
        try:
            if self.root.state() == 'iconic':
                self.root.after(100, self._restore_chrome)
                return
        except Exception:
            pass
        try:
            self.root.overrideredirect(True)
            self.apply_appwindow()
            self.apply_window_region()
        except Exception:
            pass

    # ---- 标题栏控件 ----
    def chrome_button(self, master, kind, command, tip, bg=None):
        """窗口控制：34×26 命中区，悬停铺一层方角底。"""
        c = self.colors
        w, h = self.px(34), self.px(26)
        base = bg or c['bg']
        cv = tk.Canvas(master, width=w, height=h, bg=base,
                       highlightthickness=0, bd=0, cursor='hand2')
        g = Glyph(cv, self, kind, size=self.px(12), ink='t3')
        g.set_bg(base)
        cv.create_window(w // 2, h // 2, window=g)
        hot = c['hover']

        def paint(on, col=None):
            col = col or (hot if on else base)
            try:
                cv.delete('hl')
                g.set_bg(col)
                if col != base:
                    cv.create_rectangle(1, 1, w - 1, h - 1, fill=col,
                                        outline='', tags='hl')
                    cv.tag_lower('hl')
            except Exception:
                pass

        def fade(to, ms):
            frm = g.bg
            self.tween(('chr', id(cv)), ms,
                       lambda p: paint(True, mix_hex(frm, to, p)))

        for wid in (cv, g):
            wid.bind('<Enter>', lambda e: fade(hot, self.anim_ms(160)), add='+')
            wid.bind('<Leave>', lambda e: fade(base, self.anim_ms(160)), add='+')
            wid.bind('<ButtonPress>',
                     lambda e: fade(self.colors['press'], self.anim_ms(120)),
                     add='+')
            wid.bind('<ButtonRelease>', lambda e: fade(hot, self.anim_ms(120)),
                     add='+')
            wid.bind('<ButtonRelease-1>', lambda e: command(), add='+')
        self._keyboard(cv, command)
        cv.glyph = g
        self.tooltips.append(ToolTip(self, cv, tip))
        return cv

    def round_button(self, master, size, glyph_kind, glyph_size, command, tip,
                     bg=None):
        """圆形按钮（加号）：浅灰圆角方底 + 字形，悬停加深。"""
        c = self.colors
        cv = tk.Canvas(master, width=size, height=size, bg=(bg or c['bg']),
                       highlightthickness=0, bd=0)
        g = Glyph(cv, self, glyph_kind, size=glyph_size, ink='fg')
        # 也要读得出「这是个按钮」：浅灰圆角方底 + 悬停加深，
        # 不是一枚裸字形漂在标题栏上（v2.10.0 打磨）。
        base = self.tok['fill_2']
        hot = self.tok['fill']
        g.set_bg(base)
        cv.create_window(size // 2, size // 2, window=g)

        def paint(on, col=None):
            col = col or (hot if on else base)
            try:
                cv.delete('bg')
                round_rect(cv, 0, 0, size, size, self.px(6), fill=col,
                           outline='', tags='bg')
                cv.tag_lower('bg')
                g.set_bg(col)
            except Exception:
                pass

        paint(False)

        def fade(to, ms):
            frm = g.bg
            self.tween(('rnd', id(cv)), ms,
                       lambda p: paint(True, mix_hex(frm, to, p)))

        for wid in (cv, g):
            wid.bind('<Enter>', lambda e: fade(hot, self.anim_ms(160)), add='+')
            wid.bind('<Leave>', lambda e: fade(base, self.anim_ms(160)), add='+')
            wid.bind('<ButtonPress>',
                     lambda e: fade(self.colors['press'], self.anim_ms(120)),
                     add='+')
            wid.bind('<ButtonRelease>', lambda e: fade(hot, self.anim_ms(120)),
                     add='+')
            wid.bind('<ButtonRelease-1>', lambda e: command(), add='+')
        self._keyboard(cv, command)
        cv.glyph = g        # 调用方按 kind 找图标（测试与自检都靠它）
        self.tooltips.append(ToolTip(self, cv, tip))
        return cv

    # ---- 主页面 ----
    def build_main(self):
        """标题栏 + 内容区（只有一套骨架）。

        * 列表页：方角直排，每行行内展开设置（不新建窗口）；
        * 设置页：同窗换页，标题栏左上角变成「←」面包屑。

        行数据来源只有一个——插件注册表。
        """
        self.plugin_gears = {}
        self.build_titlebar(self.main)
        if self.pane == 'set':
            self.build_set_view(self.main)
        else:
            self.build_list_view(self.main)
        # Tab 顺序照文案规范 §4：＋ → 「设置」/「←」→ 各行开关 → 各行行尾。
        chain = []
        if self.pane != 'set' and getattr(self, 'add_wrap', None) is not None:
            chain.append(self.add_wrap)
        if getattr(self, 'pane_btn', None) is not None:
            chain.append(self.pane_btn)
        if self.pane == 'set':
            chain.extend(getattr(self, '_set_focusables', []))
        else:
            chain.extend(self.switches.values())
            chain.extend(self.plugin_gears.values())
        self._set_chain(self.root, chain)

    def build_titlebar(self, master):
        """一行装下字标、加号、窗口控制、设置入口。

        间距照 design/wbox-preview.html 的极简档：左右 16/6、字标 15、
        加号 26 圆角方底、窗口控制 34×26 且用发丝线隔开。
        """
        c = self.colors
        # v2.19.2：标题栏吃 glass_hi 高光面（比窗底亮一档的纯色）。
        # 内置默认皮肤 glass_hi == glass，取色相同 = 零视觉回归。
        hi = self.tok['glass_hi']
        tb_h = self.px(self.skin.metrics.get('titlebar', 36))
        bar = tk.Frame(master, bg=hi, height=tb_h)
        bar.pack(fill='x')
        bar.pack_propagate(False)
        self.titlebar = bar

        # 右起：关闭、发丝线、最大化、最小化（设计稿 34×26 三枚）
        ctrls = tk.Frame(bar, bg=hi)
        ctrls.pack(side='right', padx=(0, self.px(4)))
        self.chrome_button(ctrls, 'close', self.on_close,
                           '关闭面板（守护在后台继续运行）', bg=hi).pack(side='right')
        tk.Frame(ctrls, bg=c['line'], width=self.px(1)).pack(
            side='right', fill='y', pady=self.px(9), padx=self.px(4))
        self.max_wrap = self.chrome_button(ctrls, 'max', self.on_max,
                                           '最大化 / 还原窗口', bg=hi)
        self.max_wrap.pack(side='right')
        self.chrome_button(ctrls, 'min', self.on_min,
                           '最小化', bg=hi).pack(side='right')

        # 加号：唯一动作按钮（装插件）。设置页里不出现——设计稿在 set 页把
        # .p-add 一起 display:none，装插件跟"改设置"不是一件事。
        size = self.px(26)
        self.add_wrap = self.round_button(
            bar, size, 'plus', self.px(15),
            self.on_add_plugin,
            '安装插件：选一个插件文件，装好后立即生效。', bg=hi)
        if self.pane != 'set':
            self.add_wrap.pack(side='right', padx=(0, self.px(6)))
        self.add_btn = getattr(self.add_wrap, 'glyph', self.add_wrap)
        self.add_wrap.configure(
            cursor='hand2' if not self.plugins_ro else 'arrow')

        # 设置入口：标题栏一枚纯文字「设置」，点它同窗换页；
        # 进设置页后换成「← 设置」面包屑（设计稿 p-back / p-crumb）。
        if self.pane == 'set':
            back = tk.Label(bar, text='←', bg=hi, fg=c['t2'],
                            font=self.f_body, padx=self.px(8),
                            cursor='hand2')
            back.pack(side='left', padx=(self.px(6), 0))
            back.bind('<ButtonRelease-1>', lambda e: self.toggle_pane())
            back.bind('<Enter>', lambda e: back.configure(bg=c['hover']),
                      add='+')
            back.bind('<Leave>', lambda e: back.configure(bg=hi),
                      add='+')
            self._keyboard(back, self.toggle_pane)
            self.pane_btn = back
        else:
            txt = tk.Label(bar, text='设置', bg=hi, fg=c['t2'],
                           font=self.f_body, padx=self.px(9), cursor='hand2')
            txt.pack(side='right', padx=(0, self.px(4)))
            txt.bind('<ButtonRelease-1>', lambda e: self.toggle_pane())
            txt.bind('<Enter>', lambda e: txt.configure(bg=c['hover']),
                     add='+')
            txt.bind('<Leave>', lambda e: txt.configure(bg=hi), add='+')
            self._keyboard(txt, self.toggle_pane)
            self.pane_btn = txt

        # 左：字标。右上角已经有「设置」，字标只是身份标识——同一件事挂两个
        # 入口既重复又容易误触，所以字标不绑点击（v2.12.2），只留拖动。
        self.brand_wrap = tk.Frame(bar, bg=hi, padx=self.px(8),
                                   pady=self.px(4), cursor='arrow')
        self.brand_wrap.pack(side='left', padx=(self.px(8), 0))
        # v2.15.0 B 案：字标吃强调色（inv = token on）。默认皮肤里 on 是近黑，
        # 与原来的 fg 几乎同色，等于零视觉回归；第三方配色主题才会显出颜色。
        brand = tk.Label(self.brand_wrap, text='WBOX', bg=hi, fg=c['inv'],
                         font=self.f_wordmark, cursor='arrow')
        brand.pack(side='left')
        self.brand_btn = brand        # 测试与键盘焦点靠它定位字标
        # v2.19.0：真实权限状态常驻标题栏（只认令牌，不认 --mode）。
        # v2.19.2：文字徽章换成锁形状态图标（几何同 glyph 'admin'）——
        # 管理员吃强调色、非管理员吃 t3，人话说明进悬停提示，标题栏更安静。
        self.mode_badge = Glyph(
            self.brand_wrap, self, 'admin', size=self.px(15),
            ink=('inv' if is_admin() else 't3'))
        self.mode_badge.set_bg(hi)
        self.mode_badge.configure(cursor='arrow')
        self.mode_badge.pack(side='left', padx=(self.px(8), 0))
        _mode_tip = runtime_mode.status_text()
        _notice = runtime_mode.mode_notice()
        if _notice:
            _mode_tip += '\n' + _notice
        self.tooltips.append(ToolTip(self, self.mode_badge, _mode_tip))
        for w in (self.brand_wrap, brand, self.mode_badge):
            # 拖动是窗口手势，标题栏和字标都能拖。
            w.bind('<Button-1>', self._drag_start, add='+')
            w.bind('<B1-Motion>', self._drag_move, add='+')
        bar.bind('<Button-1>', self._drag_start, add='+')
        bar.bind('<B1-Motion>', self._drag_move, add='+')
        if self.pane == 'set':
            tk.Label(bar, text='设置', bg=hi, fg=c['t3'],
                     font=self.f_body).pack(side='left', padx=(self.px(6), 0))

    def build_list_view(self, master):
        """插件列表：方角直排，行间 1px 发丝线。"""
        c = self.colors
        self.row_h = self.px(self.skin.metrics.get('row', 40))
        body_px = 0
        card_pad = 0
        board_w = self.content_width()
        row_w = board_w
        self.row_base = c['bg']

        board = tk.Canvas(master, bg=c['bg'], highlightthickness=0, bd=0,
                          width=board_w, height=self.row_h)
        board.pack(fill='x', padx=body_px, pady=0)
        self.board = board

        y = card_pad
        for i, entry in enumerate(self.entries):
            row, row_h = self.make_row(board, entry, i, card_pad, row_w, y)
            y += self.row_h
            if self.inline_open == entry.id:
                y += self.make_inline(board, entry, card_pad, row_w, y)

        board_h = y + card_pad
        board.configure(height=board_h)
        self.board_full_h = board_h

        if not self.entries:
            box = tk.Frame(master, bg=c['bg'])
            box.pack(fill='x', pady=self.px(14))
            tk.Label(box, text='还没有安装任何插件\n'
                               '主程序不附带插件，从插件库下载后用右上角 ＋ 安装',
                     bg=c['bg'], fg=c['t3'], font=self.f_body,
                     anchor='w', justify='left').pack(fill='x')
            btns = tk.Frame(box, bg=c['bg'])
            btns.pack(anchor='w', pady=(self.px(10), 0))
            self.capsule_button(btns, '安装插件', self.on_add_plugin).pack(
                side='left')
            self.capsule_button(btns, '插件库', self.on_plugin_repo,
                                primary=False).pack(side='left',
                                                    padx=(self.px(8), 0))
        self._bind_wheel(board, board)

    def capsule_button(self, master, text, command, primary=True):
        """整宽胶囊之外的单枚胶囊按钮（空态引导 / 皮肤安装入口 / 弹框共用）。"""
        c = self.colors
        h = self.px(30)
        fill = c['fg'] if primary else c['fill']
        fg = c['bg'] if primary else c['fg']
        cv = tk.Canvas(master, bg=c['bg'], highlightthickness=0, bd=0,
                       height=h, cursor='hand2')
        lbl = tk.Label(cv, text=text, bg=fill, fg=fg, font=self.f_body)
        cv.update_idletasks()
        w = lbl.winfo_reqwidth() + self.px(36)
        cv.configure(width=w)
        round_rect(cv, 0.5, 0.5, w - 0.5, h - 0.5, 0, fill=fill,
                   outline='', tags='cap')
        cv.create_window(w // 2, h // 2, window=lbl)
        for wdg in (cv, lbl):
            wdg.bind('<ButtonRelease-1>', lambda e: command())
        # 焦点环画在实心底上时用反色，否则 fg 环叠 fg 底看不见
        self._keyboard(cv, command, ring_color=(c['bg'] if primary else c['fg']))
        return cv

    # ---- 键盘可达与焦点环（文案规范 §4） ----
    def _ring(self, cv, on, color=None):
        """Canvas 焦点环：1px、距边 2px。Tk 画不出控件外偏移，偏移向内实现；
        hover 只删自己的底色 tag，不碰 focusring，所以环不会被悬停盖掉。"""
        try:
            cv.delete('focusring')
            if on:
                w, h = int(cv.cget('width')), int(cv.cget('height'))
                ins = self.px(2)
                cv.create_rectangle(
                    ins + 0.5, ins + 0.5, w - ins - 0.5, h - ins - 0.5,
                    outline=color or self.colors['fg'], width=1,
                    tags='focusring')
        except Exception:
            pass

    def _keyboard(self, widget, command, ring_color=None):
        """Enter / Space 激活 + 焦点可见。Canvas 画环，Frame/Label 用 1px 外框。"""
        try:
            widget.configure(takefocus=1)
        except Exception:
            pass
        widget.bind('<Return>', lambda e: command(), add='+')
        widget.bind('<space>', lambda e: command(), add='+')
        if isinstance(widget, tk.Canvas):
            widget.bind('<FocusIn>',
                        lambda e: self._ring(widget, True, ring_color), add='+')
            widget.bind('<FocusOut>', lambda e: self._ring(widget, False), add='+')
        else:
            def fin(e):
                try:
                    widget.configure(highlightthickness=1,
                                     highlightbackground=self.colors['fg'],
                                     highlightcolor=self.colors['fg'])
                except Exception:
                    pass

            def fout(e):
                try:
                    widget.configure(highlightthickness=0)
                except Exception:
                    pass
            widget.bind('<FocusIn>', fin, add='+')
            widget.bind('<FocusOut>', fout, add='+')

    def _set_chain(self, win, widgets):
        """显式 Tab 链：Tk 默认遍历序是创建序，排不出设计稿要求的
        「＋ → 字标 → 各行开关 → 各行行尾」，所以自己接管 Tab / Shift+Tab。"""
        win._focus_chain = [w for w in widgets if w is not None]
        win.bind('<Tab>', lambda e: self._tab_step(win, 1), add='+')
        # Windows Tk 没有 ISO_Left_Tab 这个 keysym，Shift+Tab 走 Shift-Tab
        try:
            win.bind('<ISO_Left_Tab>', lambda e: self._tab_step(win, -1), add='+')
        except tk.TclError:
            win.bind('<Shift-Tab>', lambda e: self._tab_step(win, -1), add='+')

    def _tab_step(self, win, step):
        chain = [w for w in getattr(win, '_focus_chain', [])
                 if w.winfo_exists()]
        if not chain:
            return 'break'
        cur = win.focus_get()
        i = chain.index(cur) if cur in chain else (-1 if step > 0 else 0)
        chain[(i + step) % len(chain)].focus_set()
        return 'break'

    def dialog(self, title, body, buttons, extra=None):
        """自绘模态弹框：动词按钮、焦点默认落在最后一个（安全）按钮、Esc = 安全按钮。

        buttons = [(文字, 返回值), ...]：第一枚是主动作（最右、实心），
        其余是安全动作。Enter 只触发当前焦点按钮，绝不默认触发危险动作。
        messagebox 的「确定 / 是」改不成动词，所以确认框一律走这里。
        """
        c = self.colors
        win = tk.Toplevel(self.root)
        win.overrideredirect(True)
        win.configure(bg=c['line'])
        try:
            win.attributes('-topmost', True)
        except Exception:
            pass
        if self.probe:
            win.attributes('-alpha', 0.0)
        inner = tk.Frame(win, bg=c['bg'], padx=self.px(20), pady=self.px(16))
        inner.pack(fill='both', expand=True, padx=1, pady=1)
        tk.Label(inner, text=title, bg=c['bg'], fg=c['fg'], font=self.f_row,
                 anchor='w').pack(fill='x')
        tk.Label(inner, text=body, bg=c['bg'], fg=c['t2'], font=self.f_body,
                 anchor='w', justify='left',
                 wraplength=self.px(340)).pack(fill='x', pady=(self.px(8), 0))
        if extra:
            tk.Label(inner, text=extra, bg=c['bg'], fg=c['t3'],
                     font=self.f_small, anchor='w', justify='left',
                     wraplength=self.px(340)).pack(fill='x', pady=(self.px(8), 0))
        foot = tk.Frame(inner, bg=c['bg'])
        foot.pack(fill='x', pady=(self.px(16), 0))
        result = [buttons[-1][1]]

        def pick(val):
            result[0] = val
            try:
                win.grab_release()
            except Exception:
                pass
            win.destroy()

        picks = []
        for i, (text, val) in enumerate(buttons):
            b = self.capsule_button(foot, text, lambda v=val: pick(v),
                                    primary=(i == 0))
            b.pack(side='right', padx=(self.px(8), 0))
            picks.append(b)
        win.update_idletasks()
        w, h = win.winfo_reqwidth(), win.winfo_reqheight()
        par = self.parent()
        x = par.winfo_rootx() + max(0, (par.winfo_width() - w) // 2)
        y = par.winfo_rooty() + max(0, (par.winfo_height() - h) // 2)
        win.geometry('%dx%d+%d+%d' % (w, h, x, y))
        win.bind('<Escape>', lambda e: pick(buttons[-1][1]))
        self._set_chain(win, picks)
        self._dialog_win = win
        self._dialog_picks = picks
        win.grab_set()
        picks[-1].focus_set()
        win.wait_window()
        self._dialog_win = None
        self._dialog_picks = []
        return result[0]

    def confirm(self, title, body, ok_text, extra=None):
        """L2 危险确认：标题带对象、正文讲后果与可逆、按钮用具体动词。"""
        return bool(self.dialog(title, body, [(ok_text, True), ('取消', False)],
                                extra=extra))

    def _error(self, title, body, can_retry=False):
        """错误弹框：人话 + 下一步，不给裸「确定」。返回用户是否选了「重试」。"""
        buttons = ([('重试', True), ('关闭', False)] if can_retry
                   else [('关闭', False)])
        return bool(self.dialog(title, body, buttons)) and can_retry

    def make_row(self, board, entry, i, card_pad, row_w, y):
        """一行：图标 / 名称 / 版本号 / 状态点 / 开关 / 行尾箭头。
        行自己是一块 Canvas，悬停底板画在它上面，子控件用 create_window 摆位。"""
        c = self.colors
        rh = self.row_h
        row = tk.Canvas(board, bg=self.row_base, highlightthickness=0, bd=0,
                        width=row_w, height=rh)
        board.create_window(card_pad, y, window=row, anchor='nw')
        row.w = row_w

        if i:
            row.create_line(0, 0.5, row_w, 0.5, fill=c['line'])

        icon_px = self.px(self.skin.metrics.get('icon', 16))
        pad_l = self.px(14)
        gap = self.px(10)
        # v2.19.0：插件本身可用、但开关落在管理员专属键上（小飞机 / 游戏
        # 加加联动）：普通模式下置灰并写明原因，开关显示守护 overlay 后的
        # 实际值 False，不能出现「显示开着、实际不执行」。
        locked, lock_why, lock_label = plugin_switch_lock(entry)
        # v2.15.0 状态点：开关说「你要不要」，点说「现在到底跑没跑」。
        # v2.19.0 起 needs_admin / 开关被锁的行不画点，状态由行尾文案说。
        # v2.21.0 恢复三档：off 档判定照跑，只是不画。
        dot_mode = self.plugin_dot
        dot = None
        if (dot_mode != 'off'
                and entry.status != plugin_host.STATUS_NEEDS_ADMIN
                and not locked):
            dot = plugin_dot_state(entry, self.runtime_state.get(entry.id),
                                   self.vars[entry.id].get())
        dot_col = plugin_dot_color(c, dot) if dot else None
        # 角标档的关闭态不挂：图标本身就是灰的（t2×0.84），灰点贴上去只差
        # 一档亮度，7px 也分不开；开关已经把「这行是关的」说清楚了。
        icon_badge = dot_col if (dot_mode == 'badge' and dot != 'off') else None
        icon = Glyph(row, self, entry.icon, size=icon_px, badge=icon_badge)
        icon.set_bg(self.row_base)
        # 角标把 Canvas 撑到 icon_px + px(6) 且图标下移 px(6)，视觉中心跟着
        # 掉了 px(3)——y 减回来，六行图标才在同一条横线上。
        row.create_window(pad_l, rh // 2 - (self.px(3) if icon_badge else 0),
                          window=icon, anchor='w')

        sw_w = self.px(36)
        tail = self.px(22)
        tail_gap = self.px(4)
        name_x = pad_l + icon_px + gap
        # v2.12.1：版本号必须有地方露出来——行尾留一枚「v2.1.1」小字
        # （设计稿 .p-row .hint 的位置），展开后来源行再写全。
        ver_lbl = None
        dotv = None
        needs_admin = entry.status == plugin_host.STATUS_NEEDS_ADMIN
        # 「需管理员，已跳过」/「普通用户模式不可用」比版本号长，占宽按文案给；
        # 这是状态说明，不能只在悬停提示里说，否则用户会以为插件坏了。
        ver_w = self.px(118) if locked else (
            self.px(98) if needs_admin else (
                self.px(44) if getattr(entry, 'version', '') else 0))
        # 行内档的点槽 16px（5+6+5）从行尾 px(24) 的冗余里借 10px 出来：
        # 名称列 310→300，最长的「关机清理回收站」约 91px，仍然宽裕。
        # 角标 / 不显示两档不占宽，name_w 保持原样。
        dot_slot = self.px(10) if (dot_mode == 'row' and ver_w) else 0
        name_w = max(self.px(40), row_w - name_x - tail - tail_gap
                     - sw_w - self.px(24) - ver_w - dot_slot)
        name = tk.Label(row, text=entry.name, bg=self.row_base, fg=c['fg'],
                        font=self.f_row, anchor='w')
        row.create_window(name_x, rh // 2, window=name, anchor='w',
                          width=name_w, height=rh)
        if entry.tip:
            self.tooltips.append(ToolTip(self, name, entry.tip))
        if ver_w:
            # 版本号跟着点一起说话：异常提到 fg（不只靠红色传达），
            # 关闭退到 t4（整行安静下来）。点本身仍是主信号。
            ver_fg = c['t3']
            if dot == 'bad':
                ver_fg = c['fg']
            elif dot == 'off':
                ver_fg = c['t4']
            ver_lbl = tk.Label(
                row,
                text=('需管理员，已跳过' if needs_admin else (
                    lock_label if locked else 'v%s' % entry.version)),
                bg=self.row_base,
                fg=(c['t3'] if (needs_admin or locked) else ver_fg),
                font=self.f_small, anchor='e')
            if locked:
                self.tooltips.append(ToolTip(self, ver_lbl,
                                             lock_why or lock_label))
            ver_x = (row_w - self.px(10) - tail - tail_gap - sw_w
                     - self.px(6))
            row.create_window(ver_x, rh // 2, window=ver_lbl, anchor='e')
            if dot_mode == 'row' and dot:
                dotv = Dot(row, self, dot_col, size=self.px(6))
                dotv.set_bg(self.row_base)
                row.create_window(ver_x - ver_w - self.px(5), rh // 2,
                                  window=dotv, anchor='e')

        sw = Switch(row, self, value=self.vars[entry.id].get(),
                    command=self.on_toggle)
        sw.set_bg(self.row_base)
        row.create_window(row_w - self.px(10) - tail - tail_gap,
                          rh // 2, window=sw, anchor='e')
        if self.readonly or needs_admin or locked:
            sw.set_enabled(False)
        self.switches[entry.id] = sw

        more = Glyph(row, self, 'chev_r', size=self.px(14))
        more.set_bg(self.row_base)
        row.create_window(row_w - self.px(12), rh // 2, window=more, anchor='e')
        self.plugin_gears[entry.id] = row
        row.configure(cursor='hand2')
        row.bind('<ButtonRelease-1>',
                 lambda e, ent=entry: self.toggle_inline(ent))
        self._keyboard(row, lambda ent=entry: self.toggle_inline(ent))
        # v2.10.0 修「点不开」：行面大部分被子控件盖住（Tk 事件不穿透
        # create_window），只绑 row 时点名称/图标/右箭头全无响应。
        # 开关除外——它有自己的 toggle，不能连带展开。
        # 状态点也是 create_window 的子控件，不绑就点不动（同一类坑）。
        clickable = [icon, name, more]
        if dotv is not None:
            clickable.append(dotv)
        for w in clickable:
            w.configure(cursor='hand2')
            w.bind('<ButtonRelease-1>',
                   lambda e, ent=entry: self.toggle_inline(ent))
        if ver_lbl is not None:
            ver_lbl.configure(cursor='hand2')
            ver_lbl.bind('<ButtonRelease-1>',
                         lambda e, ent=entry: self.toggle_inline(ent))

        kids = [icon, name, sw]
        if ver_lbl is not None:
            kids.append(ver_lbl)
        if dot:
            kids.append(dotv)
        self.bind_row_hover(row, kids, None)
        return row, rh

    def bind_row_hover(self, row, kids, tail):
        """整行悬停：铺一层方角底板，子控件底色同步跟上（Tk 没有真透明）。"""
        c = self.colors
        rh = row.winfo_reqheight() or self.row_h
        w = getattr(row, 'w', 0) or row.winfo_reqwidth()

        def paint(on):
            row.delete('hl')
            col = c['hover'] if on else self.row_base
            if on:
                row.create_rectangle(1, 1, w - 1, rh - 1, fill=col,
                                     outline='', tags='hl')
                row.tag_lower('hl')
            for k in kids:
                if k is not None:
                    try:
                        k.set_bg(col)
                    except AttributeError:
                        k.configure(bg=col)
            if tail is not None:
                tail.configure(bg=col)
                try:
                    for sub in tail.winfo_children():
                        sub.set_bg(col)
                except Exception:
                    pass

        targets = [row] + [k for k in kids if k is not None]
        for t in targets:
            t.bind('<Enter>', lambda e: paint(True), add='+')
            t.bind('<Leave>', lambda e: paint(False), add='+')

    # ---- 极简档：行内展开 + 同窗换页 ----
    INLINE_MAX = 3          # 行内先摊前 3 项，「全部 N 项设置…」再摊全量

    def toggle_inline(self, entry):
        opening = self.inline_open != entry.id
        self.inline_open = entry.id if opening else None
        if not opening or self.inline_full != entry.id:
            self.inline_full = None
        self.rebuild()

    def toggle_inline_full(self, entry):
        self.inline_full = None if self.inline_full == entry.id else entry.id
        self.rebuild()

    def make_inline(self, board, entry, card_pad, row_w, y):
        """行内展开：设置项直接摊在这行底下，不新建 Toplevel。

        极简档的性能账在这里：少一个窗口句柄、少一套 z 序、展开收合零动画，
        代价是列表会跳动（设计稿明确接受）。
        """
        # 设计稿 .p-expand 底色 #F7F7F7 / 深色 #181818，比窗口底深一档，
        # 但比"卡片"轻：极简档没有卡片阴影，全靠这一层色差说明归属。
        bg = self.tok['fill_2']
        c = self.colors
        box = tk.Frame(board, bg=bg)
        # 展开块缩进到名称列（图标 14 + 图标 22 + 间距 14 ≈ 40），
        # 与设计稿 .p-expand padding-left:40px 对齐，视觉上归属上面那一行。
        indent = tk.Frame(box, bg=bg)
        indent.pack(fill='both', expand=True, padx=(self.px(26), 0))
        cfg = effective_cfg(entries=self.entries_all)
        specs = list(getattr(entry, 'settings', None) or [])
        # 展开块的底色不是窗口底：让所有子控件工厂读到的 bg 暂时跟着换，
        # 否则 int/choice/path 这几类控件会画出白色方块。
        old_bg = self.colors['bg']
        self.colors['bg'] = bg
        self._setting_switches = {}
        try:
            full = self.inline_full == entry.id
            show = specs if full else specs[:self.INLINE_MAX]
            # 设计稿 .p-expand padding-top:8px；顶部留一点，展开块才不会贴住
            # 上一行的分隔线。
            tk.Frame(indent, bg=bg, height=self.px(4)).pack(fill='x')
            for spec in show:
                self.build_inline_item(indent, entry, spec, cfg, bg)
        finally:
            self.colors['bg'] = old_bg
        if len(specs) > self.INLINE_MAX:
            txt = ('收起额外设置' if full else '全部 %d 项设置…' % len(specs))
            ml = tk.Label(indent, text=txt, bg=bg, fg=c['t2'],
                          font=self.f_small, anchor='w', cursor='hand2',
                          padx=self.px(2), pady=self.px(2))
            ml.pack(fill='x', padx=self.px(14), pady=(self.px(2), self.px(2)))
            ml.bind('<Button-1>',
                    lambda e, ent=entry: self.toggle_inline_full(ent))
        if not specs:
            tk.Label(indent, text='这个插件没有可调项', bg=bg, fg=c['t3'],
                     font=self.f_small, anchor='w').pack(
                fill='x', padx=self.px(14), pady=self.px(6))
        # 来源一行：装完之后也能看见"这插件是哪一版、谁给的、要碰什么"。
        # v2.12.1：版本号放最前——极简档没有版本胶囊，这里是唯一能核对的地方。
        pub = (getattr(entry, 'publisher', '') or '').strip()
        perms = list(getattr(entry, 'permissions', None) or ())
        src_parts = []
        ver = (getattr(entry, 'version', '') or '').strip()
        src_parts.append('版本 v' + ver if ver else '版本未知')
        src_parts.append('发布者：' + (pub or '未声明（来源不明）'))
        # v2.19.1：权限行同时说清管理员令牌要求。manifest 的 requires_admin
        # 与当前令牌无关——这里展示的是插件自己的声明，不是运行时状态；
        # 运行中是否放行由行尾状态点 / 「需管理员，已跳过」负责。
        src_parts.append('需要管理员权限' if getattr(entry, 'requires_admin', False)
                         else '不需要管理员权限')
        if perms:
            labels = [plugin_package.PERMISSION_LABELS.get(p, p + '（未登记）')
                      for p in perms[:4]]
            src_parts.append('权限：' + '、'.join(labels))
        src = tk.Label(indent, text=' · '.join(src_parts), bg=bg, fg=c['t3'],
                       font=self.f_small, anchor='w', justify='left',
                       wraplength=max(self.px(220), row_w - self.px(80)))
        src.pack(fill='x', padx=self.px(14), pady=(self.px(2), self.px(2)))
        # 卸载：设计稿 .p-del 是带 1px 描边的方角按钮，不是一行红字。
        # 方角 + 描边把「破坏性操作」和普通设置项区分开，也离手指远一点。
        del_row = tk.Frame(indent, bg=bg)
        del_row.pack(fill='x', padx=self.px(14), pady=(self.px(6), self.px(8)))
        del_btn = tk.Frame(del_row, bg=bg, highlightthickness=1,
                           highlightbackground=c['line'],
                           highlightcolor=c['line'], cursor='hand2')
        del_btn.pack(anchor='w')
        rm = tk.Label(del_btn, text='卸载此插件', bg=bg, fg=c['danger'],
                      font=self.f_small, anchor='w', cursor='hand2',
                      padx=self.px(10), pady=self.px(4))
        rm.pack()
        hover_bg = mix_hex(bg, c['danger'], 0.08)

        def paint_del(on):
            col = hover_bg if on else bg
            del_btn.configure(bg=col)
            rm.configure(bg=col)

        for w in (del_btn, rm):
            w.bind('<ButtonRelease-1>',
                   lambda e, ent=entry: self.on_delete_plugin(ent))
            w.bind('<Enter>', lambda e: paint_del(True), add='+')
            w.bind('<Leave>', lambda e: paint_del(False), add='+')
        self._keyboard(rm, lambda ent=entry: self.on_delete_plugin(ent))
        box.update_idletasks()
        hh = max(self.px(30), box.winfo_reqheight())
        board.create_window(card_pad, y, window=box, anchor='nw',
                            width=row_w, height=hh)
        return hh

    def build_inline_item(self, master, entry, spec, cfg, bg):
        """极简档行内展开的一行（设计稿 .p-item：30 高、标签左、值右）。

        行内版设置行：不写第二行说明
        （hint 收进 Tooltip），开关用 30×16 的小号。这样 4 项设置只占
        120 px，展开时窗口不会一下子顶到屏幕上沿——旧版每项 60+ px，
        展开后窗口从 409 长到 969，直接把点中的那一行顶走。
        """
        c = dict(self.colors)
        c['bg'] = bg
        allowed, why = runtime_mode.setting_allowed(spec['key'])
        ro = self.readonly or not allowed or \
            entry.status == plugin_host.STATUS_NEEDS_ADMIN
        hint = spec.get('hint') or ''
        if not allowed:
            hint = (hint + ' · ' + why) if hint else why
        row = tk.Frame(master, bg=bg, height=self.px(30))
        row.pack(fill='x', padx=(self.px(14), self.px(32)))
        row.pack_propagate(False)
        lb = tk.Label(row, text=spec['label'], bg=bg,
                      fg=(c['t3'] if ro else c['fg']), font=self.f_body,
                      anchor='w')
        lb.pack(side='left', fill='y')
        if hint:
            self.tooltips.append(ToolTip(self, lb, hint))

        typ = spec['type']
        if typ == 'bool':
            cur = bool(cfg_get_path(cfg, spec['key'], False))
            sw = Switch(row, self, value=cur, small=True,
                        command=lambda sp=spec: self.on_setting_bool(
                            entry, sp, self.switch_of(sp['key'])))
            sw.set_bg(bg)
            sw.pack(side='right', padx=(self.px(8), 0))
            if ro:
                sw.set_enabled(False)
            self._setting_switches[spec['key']] = sw
            return row

        ink = c['t3'] if ro else c['fg']
        if typ == 'int':
            try:
                cur = int(cfg_get_path(cfg, spec['key'], spec['min']))
            except (TypeError, ValueError):
                cur = spec['min']
            cur = max(spec['min'], min(spec['max'], cur))
            unit = spec.get('unit') or ''
            state = [cur]
            var = tk.StringVar(row, value=('%d %s' % (cur, unit)).strip())
            plus = tk.Label(row, text='+', bg=bg, fg=ink, font=self.f_small,
                            padx=self.px(6), cursor=('arrow' if ro else 'hand2'))
            plus.pack(side='right')
            tk.Label(row, textvariable=var, bg=bg, fg=c['t3'],
                     font=self.f_small, anchor='e', width=6).pack(side='right')
            minus = tk.Label(row, text='−', bg=bg, fg=ink, font=self.f_small,
                             padx=self.px(6), cursor=('arrow' if ro else 'hand2'))
            minus.pack(side='right')

            def step(delta):
                new = max(spec['min'], min(spec['max'], state[0] + delta))
                if new == state[0]:
                    return
                if self.write_setting(entry, spec, new):
                    state[0] = new
                    var.set(('%d %s' % (new, unit)).strip())

            if not ro:
                minus.bind('<Button-1>', lambda e: step(-spec.get('step', 1)))
                plus.bind('<Button-1>', lambda e: step(spec.get('step', 1)))
            return row

        if typ == 'choice':
            try:
                cur = str(cfg_get_path(cfg, spec['key'], spec['options'][0][0]))
            except (KeyError, IndexError):
                cur = ''
            buttons = {}

            def paint(btn, on):
                btn.configure(bg=(c['fg'] if on else bg),
                              fg=(c['bg'] if on else c['t2']))

            def pick(value):
                if ro:
                    return
                if self.write_setting(entry, spec, value):
                    for v, b in buttons.items():
                        paint(b, v == value)

            for value, label in reversed(list(spec['options'])):
                b = tk.Label(row, text=label, font=self.f_small,
                             padx=self.px(6), pady=self.px(1),
                             cursor=('arrow' if ro else 'hand2'))
                b.pack(side='right', padx=(self.px(4), 0))
                buttons[value] = b
                paint(b, value == cur)
                if not ro:
                    b.bind('<Button-1>', lambda e, v=value: pick(v))
            return row

        # path：标签左、值右；值旁一枚「选择」，点它开文件对话框。
        cur = str(cfg_get_path(cfg, spec['key'], '') or '')
        shown = os.path.basename(cur) if cur else '自动查找'
        # 先 pack 按钮再 pack 值：pack 是"先占先得"，反了会把「选择」挤到
        # 文件名左边（值右对齐、按钮在最右，设计稿 p-item 的顺序）。
        btn = tk.Label(row, text='选择', bg=bg,
                       fg=(c['t3'] if ro else c['t2']), font=self.f_small,
                       cursor=('arrow' if ro else 'hand2'), padx=self.px(6))
        btn.pack(side='right')
        val = tk.Label(row, text=shown, bg=bg, fg=c['t3'],
                       font=self.f_small, anchor='e')
        val.pack(side='right')

        def choose():
            if ro:
                return
            try:
                path = filedialog.askopenfilename(
                    parent=self.root, title='选择「%s」' % spec['label'],
                    filetypes=[('程序', '*.exe'), ('所有文件', '*.*')])
            except Exception:
                return
            if not path:
                return
            if self.write_setting(entry, spec, path.replace('/', '\\')):
                val.configure(text=os.path.basename(path) or path)

        if not ro:
            btn.bind('<Button-1>', lambda e: choose())
            val.bind('<Button-1>', lambda e: choose())
        return row

    def toggle_pane(self):
        self.pane = 'set' if self.pane == 'list' else 'list'
        self.inline_open = None
        self.rebuild()

    def build_set_view(self, master):
        """极简档的设置页：同一个窗口换内容，不叠浮层。

        尺寸照 design/wbox-skins.html 的 .p-set：分组头 24 高、行固定 36 高、
        行内边距 0 12 0 14、值用等宽小字。行高必须写死而不是靠 pady 撑——
        靠 pady 撑出来的行只有 27 左右，整页会显得比列表页挤。
        v2.9.0：套 Canvas 视口，矮屏溢出时滚轮可达（设计稿「不建滚动容器」
        指不叠独立滚动窗，视口在不超屏时与整块 Frame 无异）。
        """
        c = self.colors
        bg = c['bg']
        outer = tk.Frame(master, bg=bg)
        outer.pack(fill='both', expand=True)
        # 设置页也套一层 Canvas 视口：不超屏时和整块 Frame 无异（窗口按内容长），
        # 超屏时滚轮可达，避免「窗口高度按内容长」在矮屏上把关于组截掉。
        cv = tk.Canvas(outer, bg=bg, highlightthickness=0, bd=0)
        cv.pack(fill='both', expand=True)
        wrap = tk.Frame(cv, bg=bg)
        self.set_canvas = cv
        self.set_inner = wrap
        self._set_window_id = cv.create_window(0, 0, window=wrap, anchor='nw')
        pad_l = self.px(14)
        pad_r = self.px(12)
        self._set_focusables = []
        cfg = effective_cfg(entries=self.entries_all)
        try:
            mono = tkfont.Font(root=self.root, family='Consolas',
                               size=-self.px(11))
        except Exception:
            mono = self.f_small

        def group(title):
            box = tk.Frame(wrap, bg=bg, height=self.px(24))
            box.pack(fill='x')
            box.pack_propagate(False)
            tk.Label(box, text=title, bg=bg, fg=c['t3'], font=self.f_small,
                     anchor='sw', padx=pad_l, pady=self.px(3)).pack(
                fill='both', expand=True)
            # 分组头下面**不画**分隔线：设计稿里 .p-grp 没有 border，
            # 每一行自带 border-bottom，多画这一条会变成"头-线-行-线"的杂音。

        def row_box():
            row = tk.Frame(wrap, bg=bg, height=self.px(36))
            row.pack(fill='x')
            row.pack_propagate(False)
            return row

        def line(text, value='', command=None, accent=False):
            row = row_box()
            lb = tk.Label(row, text=text, bg=bg, fg=c['fg'], font=self.f_body,
                          anchor='w', padx=pad_l)
            lb.pack(side='left', fill='y')
            # accent=True 只给「守护状态」：那是这页里唯一一条「现在活着」的
            # 事实，用强调色与开关同源；其余行的值保持 t3，不抢注意力。
            val = tk.Label(row, text=value, bg=bg,
                           fg=(c['inv'] if accent else c['t3']),
                           font=mono, anchor='e', padx=pad_r)
            val.pack(side='right', fill='y')
            if command:
                for w in (row, lb, val):
                    w.configure(cursor='hand2')
                    w.bind('<ButtonRelease-1>', lambda e: command())
                    w.bind('<Enter>', lambda e: [x.configure(bg=c['hover'])
                                                 for x in (row, lb, val)], add='+')
                    w.bind('<Leave>', lambda e: [x.configure(bg=bg)
                                                 for x in (row, lb, val)], add='+')
                self._keyboard(row, command)
                self._set_focusables.append(row)
            tk.Frame(wrap, bg=c['line'], height=1).pack(fill='x')
            # 值标签挂到行上：设置页有一批「会变的事实」（守护状态/进程事件/
            # 插件健康），刷新只该改这几个 label 的文字，不整页重建——重建会
            # 丢焦点、跳滚动位置，用户正看着的那一行会跑掉。
            row.value_label = val
            return row

        def seg_row(label, options, cur_key, command):
            """`标签 … [ 选项 | 选项 ]` 一行：明暗与窗口大小共用。

            选中的那一格用强调色底 / 反色字（v2.15.0 前是 fg 底 / bg 字）。
            默认皮肤的强调色就是近黑，所以观感仍是黑白翻转；配色主题才会显色。
            """
            row = row_box()
            tk.Label(row, text=label, bg=bg, fg=c['fg'], font=self.f_body,
                     anchor='w', padx=pad_l).pack(side='left', fill='y')
            seg = tk.Frame(row, bg=c['fill'])
            seg.pack(side='right', padx=pad_r)
            for key, lab in options:
                on = key == cur_key
                # v2.15.0 B 案：选中格改成强调色底 + invfg 字。默认皮肤里
                # inv/invfg 就是 fg/bg 那一对，所以老观感不变。
                b = tk.Label(seg, text=lab, font=self.f_small,
                             padx=self.px(8), pady=self.px(2),
                             bg=(c['inv'] if on else c['fill']),
                             fg=(c['invfg'] if on else c['t2']), cursor='hand2')
                b.pack(side='left')
                b.bind('<ButtonRelease-1>', lambda e, k=key: command(k))
                self._keyboard(b, lambda k=key: command(k))
                self._set_focusables.append(b)
            tk.Frame(wrap, bg=c['line'], height=1).pack(fill='x')
            return row

        group('外观')
        # v2.23.0：皮肤 = 整块面板。默认面板内置三套配色（默认/暖灰/冷蓝），
        # 共用同一套骨架与尺寸；换风格靠将来整块换面板，不再有 .wbskin 清单
        # 与「从文件安装」入口。ui_skin 现存的旧皮肤 id 由 resolve 回落默认。
        seg_row('配色', tuple((p['id'], p['name']) for p in skins.BUILTIN),
                self.skin.id, self.set_skin)

        # v2.12.1：明暗（黑/白）必须在设置页里就能选。
        # v2.19.5：砍掉「跟随系统」，只留浅/深两档——探出来的值本来也不准。
        seg_row('明暗', (('light', '浅色'), ('dark', '深色')),
                self.appearance_pref, self.set_theme)
        # v2.12.0：窗口大小三档。和明暗同一排法，选完按新倍率重建当前页。
        seg_row('窗口大小', tuple((k, lab) for k, lab, _z in UI_SIZES),
                self.ui_size, self.set_ui_size)
        # v2.15.0：状态点挂法。默认「行内」，多数人不用进这一页；
        # 「不显示」留着——有人就是不要任何额外的点。
        # v2.20.0 曾删掉这行，v2.21.0 按用户要求恢复。
        seg_row('插件状态点', (('row', '行内'), ('badge', '角标'),
                             ('off', '不显示')),
                self.plugin_dot, self.set_plugin_dot)

        group('启动与守护')
        boot_line = row_box()
        tk.Label(boot_line, text='开机自动启动', bg=bg, fg=c['fg'],
                 font=self.f_body, anchor='w', padx=pad_l).pack(
            side='left', fill='y')
        bsw = Switch(boot_line, self, value=self.boot_var.get(),
                     command=self.on_boot_toggle)
        bsw.set_bg(bg)
        bsw.pack(side='right', padx=pad_r)
        # v2.19.0 回归修复：on_boot_toggle 从 self.switches['boot'] 取控件，
        # 这里以前只把它塞进焦点链，真实点击时取不到就 return，HKCU Run
        # 既不写也不删（VM 实测）。开关必须和其它两个开关一样登记。
        self.switches['boot'] = bsw
        self._set_focusables.append(bsw)
        boot_sep = tk.Frame(wrap, bg=c['line'], height=1)
        boot_sep.pack(fill='x')
        # 查询失败/自启项失效不能显示成「没开」：原因直接写在开关下面。
        # 标签常驻（空时隐藏），切换成功后 _set_boot_reason 原地刷新，
        # 「已失效」会立即消失，不必关掉面板再开一次。
        self.boot_note = tk.Label(
            wrap, text=self.boot_reason or '', bg=bg, fg=c['t3'],
            font=self.f_small, anchor='w', justify='left',
            wraplength=self.px(330))
        self._boot_note_pack = dict(
            fill='x', padx=pad_l, pady=(self.px(2), self.px(4)),
            after=boot_sep)
        if self.boot_reason:
            self.boot_note.pack(**self._boot_note_pack)
        for key, text, var, cmd in (
                ('tray', '启动后收进托盘', self.tray_var, self.on_tray_toggle),
                ('notify', '游戏结束提示', self.notify_var,
                 self.on_notify_toggle)):
            trow = row_box()
            tk.Label(trow, text=text, bg=bg, fg=c['fg'], font=self.f_body,
                     anchor='w', padx=pad_l).pack(side='left', fill='y')
            tsw = Switch(trow, self, value=bool(var.get()), command=cmd)
            tsw.set_bg(bg)
            tsw.pack(side='right', padx=pad_r)
            self.switches[key] = tsw
            self._set_focusables.append(tsw)
            tk.Frame(wrap, bg=c['line'], height=1).pack(fill='x')
        # v2.16.0：「守护状态」右侧带一枚启停按钮。
        # 以前这一行只会说「守护没在运行」——用户看得到问题，却没有解决它的
        # 入口（启动藏在二级菜单里，默认还收进托盘）。状态和「能怎么办」
        # 放同一行：看到问题的地方就是能下手的地方。
        snap0 = self._snap_cached()
        self._snap_wake.set()      # 进页面立刻让后台重采一拍，别等下一个 2 s
        self.set_guard = None

        def guard_line(snap):
            """守护状态 + 启停按钮。按钮按状态换装（见 _paint_guard_action）。"""
            row = row_box()
            tk.Label(row, text='守护状态', bg=bg, fg=c['fg'], font=self.f_body,
                     anchor='w', padx=pad_l).pack(side='left', fill='y')
            act = tk.Label(row, font=self.f_small, padx=self.px(10),
                           pady=self.px(1))
            # pack 先来先占：按钮先 pack 才贴最右，值再排它左边。
            act.pack(side='right', padx=(self.px(6), pad_r))
            val = tk.Label(row, text=snap['state'], bg=bg, fg=c['inv'],
                           font=mono, anchor='e')
            val.pack(side='right', fill='y')
            self.set_guard = {'row': row, 'val': val, 'act': act}
            self._paint_guard_action(snap)
            act.bind('<Button-1>', lambda e: self.on_guard_action())
            act.bind('<Enter>', lambda e: self._hover_guard_action(True),
                     add='+')
            act.bind('<Leave>', lambda e: self._hover_guard_action(False),
                     add='+')
            self._keyboard(row, self.on_guard_action)
            self._set_focusables.append(row)
            tk.Frame(wrap, bg=c['line'], height=1).pack(fill='x')
            return row

        guard_line(snap0)
        # v2.11.3：把"守护活着"拆成两件可核对的事——进程事件通道是否在工作、
        # 插件是否都加载起来了。两者都不影响守护进程存在，但都影响功能是否生效。
        ev_row = line('进程事件', snap0['events'])
        pl_row = line('插件健康', snap0['plugins'])
        self.set_guard['ev'] = ev_row.value_label
        self.set_guard['pl'] = pl_row.value_label
        if snap0['note']:
            tk.Label(wrap, text=snap0['note'], bg=bg, fg=c['t3'],
                     font=self.f_small, anchor='w', justify='left',
                     wraplength=self.px(250)).pack(
                fill='x', padx=pad_l, pady=(0, self.px(4)))

        group('运行环境')
        # 真实权限只看令牌（win_env.is_admin），启动模式看 --mode；
        # 两者不一致时给出人话说明，不让用户从「开关为什么灰了」去猜。
        line('当前权限', runtime_mode.status_text(), accent=True)
        line('启动模式', runtime_mode.intent_text())
        line('数据目录', '用户目录' if runtime_mode.is_user() else '程序目录',
             self.on_data_dir)
        _log_row = line('日志写入', '写入失败' if self.log_fail else '正常',
                        self.on_log)
        self.log_state_lbl = _log_row.value_label
        _notice = runtime_mode.mode_notice()
        if _notice:
            tk.Label(wrap, text=_notice, bg=bg, fg=c['t3'],
                     font=self.f_small, anchor='w', justify='left',
                     wraplength=self.px(330)).pack(
                fill='x', padx=pad_l, pady=(0, self.px(4)))
        if not runtime_mode.is_user():
            if runtime_mode.token_admin():
                # 高完整性级别进程 Popen 出来的子进程会继承管理员令牌：
                # 既不能可靠降级，就不给这个入口，避免「标题写着普通模式、
                # 实际仍以管理员运行」的伪降级。安装器已建好开始菜单快捷方式。
                tk.Label(wrap, text=('需要普通用户模式时，请从开始菜单打开'
                                     '「WBOX 设置（普通用户）」。'),
                         bg=bg, fg=c['t3'], font=self.f_small, anchor='w',
                         justify='left', wraplength=self.px(330)).pack(
                    fill='x', padx=pad_l, pady=(0, self.px(4)))
            else:
                # 未提权进程本来就是标准用户令牌，Popen 不会造成伪降级。
                line('以普通用户模式重新打开', '', self.on_open_user_mode)

        group('内核')
        line('游戏检测间隔', '%d 毫秒' % int(cfg.get('poll_idle_ms') or 2000))
        line('日志保留', '30 天')

        group('关于')
        line('WBOX', VERSION)
        line('打开日志目录', '', self.on_log)
        line('编辑配置文件', '', self.on_cfg)
        # v2.18.0：齿轮浮层删除后，「导出诊断」原本只在那个不可达的菜单里，
        # 这边补回设置页——诊断包是排障用的，不该因为换个入口就消失。
        line('导出诊断', '', self.on_diag)
        # 窗口按内容长高，最后一行贴着窗口边会看起来像被裁掉：留一条呼吸位
        tk.Frame(wrap, bg=bg, height=self.px(10)).pack(fill='x')

    def _bind_wheel(self, cv, inner):
        def scroll(ev):
            step = int(-ev.delta / 120) or (-1 if ev.delta > 0 else 1)
            cv.yview_scroll(step, 'units')
            return 'break'
        for w in (cv, inner) + tuple(walk(inner)):
            try:
                w.bind('<MouseWheel>', scroll)
            except Exception:
                pass

    def parent(self):
        # 弹框一律挂主窗口：浮层是无标题栏 Toplevel，挂它一旦关闭弹框会跟着没
        return self.root

    # ---- 守护快照：后台采样，UI 只读缓存（v2.19.4） ----
    def _snap_start(self):
        """起采样线程（只起一次）。UI 线程此后不再直接读心跳管道。"""
        if not self._snap_async or self._snap_thread is not None:
            return
        self._snap_stop.clear()
        t = threading.Thread(target=self._snap_loop, name='wbox-snap',
                             daemon=True)
        self._snap_thread = t
        t.start()

    def _snap_loop(self):
        """每 2 秒采一次；_snap_wake 让刚点开设置 / 刚点启停立刻重采。"""
        while not self._snap_stop.is_set():
            try:
                snap = guard_snapshot(False)
            except Exception:
                snap = None
            if snap is not None and not self._snap_stop.is_set():
                with self._snap_lock:
                    self._snap = snap
                    self._snap_seq += 1
            self._snap_wake.wait(2.0)
            self._snap_wake.clear()

    def _snap_shutdown(self):
        self._snap_stop.set()
        self._snap_wake.set()

    def _snap_cached(self):
        """最近一次快照，永不阻塞。同步模式（离线测试）照旧现取一次。"""
        if not self._snap_async:
            return guard_snapshot(self.probe)
        with self._snap_lock:
            snap = self._snap
        return snap if snap is not None else _SNAP_WAIT

    def refresh(self):
        # 400 ms 预算的管道读已经挪到 _snap_loop：这里只把缓存抄进三行标签。
        # 500 ms 一跳，比采样快，用户看到的滞后最多半拍；seq 没变就什么都不做，
        # 免得每跳都去 configure 同一段文字（Tk 每次 configure 都会触发重绘）。
        snap = self._snap_cached()
        if self._snap_seq != self._snap_applied:
            self._snap_applied = self._snap_seq
            self._sync_set_guard(snap)
        # 托盘气泡要的是"游戏结束这一拍"，2 秒一次足够；别跟着 500 ms 跳。
        now = time.time()
        if now - self._tray_last >= 2.0:
            self._tray_last = now
            self._tray_watch()
        if not self.probe:
            self.root.after(500, self.refresh)

    # ---- 设置页上的守护启停 ----
    def _paint_guard_action(self, snap):
        """启停按钮换装。

        没运行 → 强调色底（这页唯一"该立刻做的事"，和分段控件选中格同源）；
        运行中 → fill 底 + t2 字（停止是次要动作，不该一直有块黑在那儿抢眼）；
        刚点完 → 「启动中… / 停止中…」，等心跳反映过来。
        """
        g = getattr(self, 'set_guard', None)
        if not g:
            return
        c = self.colors
        run = bool(snap.get('running'))
        want = self._guard_want
        if snap.get('running') is None:
            # 第一帧快照还没到：不猜状态，只画一个不可点的占位。
            text, bgc, fgc = '…', c['fill'], c['t3']
        elif run:
            text = '停止中…' if want == 'down' else '停止守护'
            bgc, fgc = c['fill'], c['t2']
        elif want == 'up':
            text, bgc, fgc = '启动中…', c['fill'], c['t3']
        else:
            text, bgc, fgc = '启动守护', c['inv'], c['invfg']
        if self.readonly and run:
            fgc = c['t4']              # 只读：停止不可用，别画成可点的样子
        wait = snap.get('running') is None
        try:
            g['act'].configure(
                text=text, bg=bgc, fg=fgc,
                cursor=('arrow' if (wait or (self.readonly and run))
                        else 'hand2'))
        except Exception:
            pass

    def _hover_guard_action(self, on):
        g = getattr(self, 'set_guard', None)
        if not g:
            return
        c = self.colors
        try:
            label = g['act'].cget('text')
            if label == '…':          # 快照还没到，占位按钮不跟着变色
                return
            stopping = label.startswith('停止')
            if self.readonly and stopping:
                return
            if stopping:
                g['act'].configure(bg=(c['line'] if on else c['fill']))
            else:
                g['act'].configure(
                    bg=(mix_hex(c['inv'], c['bg'], 0.15) if on else c['inv']))
        except Exception:
            pass

    def on_guard_action(self):
        """设置页的守护一键启停：没运行就启动，运行中就走停止（含确认）。

        启动不需要二次确认（恢复动作），停止仍然要——它会暂停所有插件。
        返回 False 表示这一步没做成（用户取消 / 写入失败）：按钮立刻回到
        真实状态，不显示「启动中…」这种没兑现的进行态。
        """
        snap = self._snap_cached()
        run = snap.get('running')
        if run is None:
            # 第一帧快照还没到：按钮还是「…」，此时点击没有可信依据，直接忽略。
            self._snap_wake.set()
            return
        if run and self.readonly:
            self.dialog('需要管理员权限',
                        '停止守护需要在安装目录里写一个标记文件，当前权限不够。\n'
                        '请右键程序图标，以管理员身份重新打开后再试。',
                        [('知道了', True)])
            return
        if run:
            if not self.on_stop():
                self._guard_want = None
                self._sync_set_guard()
                return
            self._guard_want = 'down'
        else:
            if not self.on_start():
                self._guard_want = None
                self._sync_set_guard()
                return
            self._guard_want = 'up'
        self._guard_since = time.time()
        self._sync_set_guard()
        # 起/停不是瞬时的：守护要先被计划任务拉起来、写第一拍心跳，
        # 或者收到 stop.flag 后自行退出。这几秒加密刷新，别让用户干等。
        self.root.after(700, self._guard_poll)

    def _guard_poll(self, tries=10):
        g = getattr(self, 'set_guard', None)
        try:
            alive = bool(g and g['row'].winfo_exists())
        except Exception:
            alive = False
        if not alive:
            self._guard_want = None
            return
        snap = self._snap_cached()
        self._sync_set_guard(snap)
        want = self._guard_want
        done = (want == 'up' and snap.get('running')) or \
               (want == 'down' and snap.get('running') is False)
        if done or want is None or tries <= 0:
            self._guard_want = None
            self._sync_set_guard(snap)
            return
        # 让后台线程立刻重采一拍，下一跳就能看到真实状态
        self._snap_wake.set()
        self.root.after(600, lambda: self._guard_poll(tries - 1))

    def _sync_set_guard(self, snap=None):
        """把设置页的守护三行刷成最新事实（每 2 秒一次）。

        设置页是常驻内容不是弹框：点了启动，守护要一两秒才写心跳，没有这条
        刷新，页面会永远停在「守护没在运行」，用户以为没点成功。
        只改文字不重建控件——重建会丢焦点、跳滚动位置。
        """
        g = getattr(self, 'set_guard', None)
        if not g:
            return
        try:
            if not g['row'].winfo_exists():
                return
        except Exception:
            return
        # 起/停 8 秒还没变成想要的状态：不再显示「启动中…」，交回真实状态，
        # 免得按钮一直卡在一个假的进行态（失败的原因由 on_start 自己弹框讲）。
        if self._guard_want and time.time() - self._guard_since > 8:
            self._guard_want = None
        if snap is None:
            snap = self._snap_cached()
        try:
            g['val'].configure(text=snap['state'])
            g['ev'].configure(text=snap['events'])
            g['pl'].configure(text=snap['plugins'])
        except Exception:
            return
        self._paint_guard_action(snap)

    def save_features(self, show_msg=False, quiet=False):
        """把各插件开关 + 主题写回 config.json。

        开关的落点由插件自己的 gui_toggle() 决定（ace 一个开关写两处），
        面板不再知道 `afterburner_enabled` / `ace_*` 这些具体键名。
        必须用 load_cfg() 读回整份再写：只写开关会抹掉路径、RTSS 名单等参数
        （test_throttle_state.py 第 [9] 组盯着这条）。
        """
        if self.readonly:
            if not quiet:
                self.dialog('需要管理员权限',
                            '这项改动需要管理员权限。\n'
                            '请右键程序图标，以管理员身份重新打开后再试。',
                            [('知道了', True)])
            return False
        try:
            cfg = load_cfg()
            for entry in self.entries:
                # 普通用户模式跳过的插件没有实例，也没有可写的 toggle：
                # 别把它的配置段按默认路径写一遍（会造出假开关）。
                if entry.status != plugin_host.STATUS_OK:
                    continue
                # 当前模式下被管理员键锁住的开关没有可写语义：跳过而不是把
                # 内存里的展示值 False 落盘——那会抹掉用户原先的管理员配置。
                if plugin_switch_lock(entry)[0]:
                    continue
                plugin_switch_write(entry, cfg, bool(self.vars[entry.id].get()))
            save_cfg(cfg)
            if show_msg:
                self.dialog('已保存', '设置已保存，无需重启。', [('好', True)])
            return True
        except Exception as e:
            self.note('保存设置失败：%r' % e)
            if self._error('未能保存',
                           '设置没能保存。请检查是否有写入权限后重试，详情可查看日志。',
                           can_retry=True):
                return self.save_features(show_msg=show_msg, quiet=quiet)
            return False

    def on_toggle(self):
        # 记录点击前的状态：写盘失败必须把开关视觉状态回滚，
        # 不允许出现"开关动了但 config.json 没变"的假象。
        before = {k: bool(v.get()) for k, v in self.vars.items()}
        for key, sw in self.switches.items():
            if key in self.vars:
                self.vars[key].set(sw.value)
        if self.save_features():
            return
        for key, value in before.items():
            self.vars[key].set(value)
            sw = self.switches.get(key)
            if sw is not None:
                sw.set_value(value)

    # ---- 托盘与游戏结束提示（v2.9.0，设计稿设置页「启动与守护」） ----
    def on_tray_toggle(self):
        sw = self.switches.get('tray')
        val = bool(sw.value) if sw is not None else bool(self.tray_var.get())
        self.tray_var.set(val)
        if self.probe:
            return
        if not self.write_setting(None, {'key': 'start_in_tray'}, val):
            self.tray_var.set(not val)
            if sw is not None:
                sw.set_value(not val)
            return
        self.apply_tray_pref()

    def on_notify_toggle(self):
        sw = self.switches.get('notify')
        val = bool(sw.value) if sw is not None else bool(self.notify_var.get())
        self.notify_var.set(val)
        if self.probe:
            return
        if not self.write_setting(None, {'key': 'notify_game_end'}, val):
            self.notify_var.set(not val)
            if sw is not None:
                sw.set_value(not val)

    def apply_tray_pref(self, retry=0):
        """托盘图标存在性默认常驻：面板进程活着就该在通知区有一枚 WBOX，
        关窗即退出时随进程摘除。「启动后收进托盘」只决定关窗行为（收托盘 vs
        退出）与气泡前提，不再决定图标有没有——v2.11.1 前图标也 opt-in，
        用户默认看不到任何托盘存在，被当成没做。

        v2.12.2：开机自启时 explorer 常常还没建好通知区，NIM_ADD 会失败。
        旧实现在这里一次性放弃（TrayIcon.start 之后不再重试），于是整个会话
        没有图标；偏偏关窗又按「收进托盘」隐藏窗口，结果窗口和图标一起消失，
        只能重新启动面板。现在按 1/2/4/8/15 秒退避重试，每次失败写一行日志。
        """
        if self.probe:
            return
        icon = ICON_DARK if self.theme == 'dark' else ICON_LIGHT
        delays = (1.0, 2.0, 4.0, 8.0, 15.0)
        if self.tray is None:
            t = tray_icon.TrayIcon(icon, tip='WBOX')
            if t.start():
                self.tray = t
                self._close_without_tray = False
                self.log_line('tray', '托盘图标已就绪')
                self.root.after(200, self._tray_pump)
            elif retry < len(delays):
                self.log_line('tray', '托盘图标创建失败（%s），%.0f 秒后重试'
                              % (t.error or '原因未知', delays[retry]))
                try:
                    self.root.after(int(delays[retry] * 1000),
                                    lambda: self.apply_tray_pref(retry + 1))
                except Exception:
                    pass
            else:
                self.log_line('tray', '重试 %d 次仍失败（%s），本会话按无托盘运行'
                              % (len(delays), t.error or '原因未知'))
        else:
            self.tray.set_icon(icon)
        if not bool(self.tray_var.get()) and self.root.state() == 'withdrawn':
            self.root.deiconify()

    def _tray_shutdown(self):
        t, self.tray = self.tray, None
        if t is not None:
            t.stop()

    def _tray_pump(self):
        t = self.tray
        if t is None:
            return
        if not t.active:
            # 消息线程退出（explorer 重启、会话切换、Windows 清了通知区）：
            # 图标已经不在，自愈重建一枚，别让面板悄悄变成"没有托盘"。
            self.tray = None
            self.log_line('tray', '托盘线程已退出，重建图标')
            self.apply_tray_pref()
            return
        try:
            while True:
                cmd = t.commands.get_nowait()[0]
                if cmd == tray_icon.CMD_OPEN:
                    self.tray_open()
                elif cmd == tray_icon.CMD_EXIT:
                    self.root.destroy()
                    return
        except queue.Empty:
            pass
        self.root.after(200, self._tray_pump)

    def tray_open(self):
        self.root.deiconify()
        self._close_without_tray = False
        self.root.lift()
        try:
            self.root.focus_force()
        except Exception:
            pass

    def _tray_watch(self):
        """游戏结束气泡：心跳 active->grace/idle 且窗口正收在托盘里才弹。

        窗口可见时状态行已经写着「游戏中/游戏刚退出」，再弹气泡是打扰；
        但会话跟踪不能停，否则收托盘那一刻会拿陈旧 prev 误报。
        """
        if self.probe or self.tray is None or not bool(self.notify_var.get()):
            return
        st = guard_beat.read_status()
        cur = ''
        if isinstance(st, dict) and st.get('pid'):
            cur = str(st.get('session') or '')
        prev, self._last_session = self._last_session, cur
        if prev == 'active' and cur in ('grace', 'idle') \
                and self.root.state() == 'withdrawn':
            self.tray.balloon('游戏结束', '游戏已全部退出，守护回到空闲待命。')

    def _set_boot_reason(self, reason):
        """刷新「开机自动启动」下面那行原因；空串表示问题已消失并隐藏。

        v2.19.0：原因（如 HKCU Run 值指向旧 exe）是启动时查的，切换成功后
        不重查就会一直挂着「已失效」，与实际状态矛盾。
        """
        self.boot_reason = reason or ''
        lbl = getattr(self, 'boot_note', None)
        if lbl is None:
            return
        try:
            lbl.configure(text=self.boot_reason)
            if self.boot_reason:
                if not lbl.winfo_manager():
                    lbl.pack(**getattr(self, '_boot_note_pack', {'fill': 'x'}))
            elif lbl.winfo_manager():
                lbl.pack_forget()
        except Exception:
            pass

    def _set_autostart_safe(self, val):
        """set_autostart 的异常兜底：管理员模式写计划任务可能超时/抛 OSError。

        不能让异常直接冒进 Tk 回调——那样开关视觉状态已经翻过去、落盘却没
        成功，用户看到的是“开关开了但重启没生效”。统一转成 (rc, 说明)。
        """
        try:
            return set_autostart(val)
        except Exception as e:
            return 1, '%r' % (e,)

    def _boot_reason_now(self):
        """读取真实自启状态的原因；读不到时给出可读说明，不抛到事件循环。"""
        try:
            return autostart_detail()[1]
        except Exception as e:
            return '未能读取自启状态：%r' % (e,)

    def on_boot_toggle(self):
        sw = self.switches.get('boot')
        if not sw:
            return
        val = bool(sw.value)
        self.boot_var.set(val)
        if not self.probe:
            while True:
                rc, out = self._set_autostart_safe(val)
                if rc == 0:
                    break
                self.note('设置开机自启失败：%s' % out)
                if not self._error('未能设置开机自启',
                                   '开机自动运行没能设置成功。可以再试一次，'
                                   '或稍后回到这一页重新勾选。',
                                   can_retry=True):
                    sw.set_value(self.boot_initial)
                    self.boot_var.set(self.boot_initial)
                    self._set_boot_reason(
                        '开机自启没能设置：%s' % out)
                    return
            self.boot_initial = val
            # 写入成功后立刻用真实状态覆盖启动时查到的原因。
            self._set_boot_reason(self._boot_reason_now())
        self.save_features()

    def on_start(self):
        """启动守护。返回是否真的发出去了（设置页的按钮要据此收「启动中…」）。"""
        while True:
            try:
                rc, out = start_guard()
            except Exception as e:
                rc, out = 1, repr(e)
            if rc == 0:
                # 成功不打断（文案规范 §2.3）：设置页那行变「运行中」就够了
                self._sync_set_guard()
                return True
            self.note('启动守护失败：%s' % out)
            if not self._error('未能启动',
                               '后台守护没能启动。可以重试一次，或查看日志了解原因。',
                               can_retry=True):
                return False

    def on_stop(self):
        """停守护。返回是否写了 stop.flag（用户取消返回 False）。"""
        # 影响面大（所有插件暂停），L2 二次确认，按钮用具体动词
        if not self.confirm('停止守护？',
                            '停止后所有插件都会暂停工作，直到你再次启动。要停止吗？',
                            '停止'):
            return False
        while True:
            try:
                with open(STOP_FILE, 'w', encoding='ascii') as f:
                    f.write('stop')
            except Exception as e:
                self.note('停止守护失败：%r' % e)
                if self._error('未能停止',
                               '后台守护没能停止。可以重试一次，或查看日志了解原因。',
                               can_retry=True):
                    continue
                return False
            self._sync_set_guard()
            return True

    def _open_failed(self, what, e):
        """打开文件/目录失败：人话 + 下一步，原始异常只进日志。返回是否重试。"""
        self.note('打开%s失败：%r' % (what, e))
        return self._error('打开失败',
                           '%s没能打开。可以重试一次，详情可查看日志。' % what,
                           can_retry=True)

    def on_log(self):
        while True:
            try:
                if not os.path.exists(LOG):
                    open(LOG, 'a', encoding='utf-8').close()
                os.startfile(LOG)
                return
            except Exception as e:
                if not self._open_failed('日志', e):
                    return

    def on_data_dir(self):
        """打开当前模式的数据目录（普通用户模式 = %LOCALAPPDATA%\\WBOX）。"""
        while True:
            try:
                os.makedirs(DATA_DIR, exist_ok=True)
                os.startfile(DATA_DIR)
                return
            except Exception as e:
                if not self._open_failed('数据目录', e):
                    return

    def on_open_user_mode(self):
        """以普通用户模式重新打开面板（不提权、不改当前进程权限）。"""
        ok, why = open_user_settings()
        if ok:
            return
        self.note('以普通用户模式重开失败：%s' % why)
        self._error('未能打开',
                    '普通用户模式的面板没能启动。可以重试一次，详情可查看日志。')

    def on_diag(self):
        """导出诊断包（v2.13.0 审查项 8）：日志/事件流/配置/插件状态一个 zip。

        与 --diag 同一条路径（events.bundle）。安装目录只读时退到桌面；
        成功后直接打开所在文件夹，用户拿着 zip 就能发给人排查。
        """
        import events
        path = ''
        try:
            path = events.bundle(BASE)
        except Exception as e:
            self.log_line('diag', '诊断包生成失败：%r' % e)
        if not path:
            try:
                desktop = os.path.join(os.environ.get('USERPROFILE', ''),
                                       'Desktop')
                if os.path.isdir(desktop):
                    path = events.bundle(BASE, os.path.join(
                        desktop, 'wbox-diag.zip'))
            except Exception as e:
                self.log_line('diag', '桌面回退也失败：%r' % e)
        if not path:
            self._error('导出诊断',
                        '诊断包没能生成。安装目录和桌面都写不进去，'
                        '可以右键程序图标以管理员身份重新打开后再试。')
            return
        self.log_line('diag', '诊断包已生成：%s' % path)
        try:
            os.startfile(os.path.dirname(path))
        except Exception as e:
            self._open_failed('诊断包所在文件夹', e)

    def on_cfg(self):
        # v2.19.0：首次运行（用户目录里还没有 config.json）点「编辑配置文件」
        # 不能必然报打开失败。只在文件不存在时原子创建 {}；已有文件（包括
        # 坏 JSON）一律不动，绝不为了能打开就把用户配置覆盖掉。
        ok, why = ensure_cfg_file()
        if not ok:
            self.note('创建设置文件失败：%s' % why)
            self.dialog('无法创建设置文件',
                        '设置文件还不存在，且无法自动创建：%s\n\n'
                        '修改任一设置并保存后会自动生成。' % why,
                        [('好', True)])
            return
        while True:
            try:
                os.startfile(CFG)
                return
            except Exception as e:
                if not self._open_failed('设置文件', e):
                    return

    def on_plugin_repo(self):
        """打开官方插件库（GitHub 仓库）。

        本体 v2.11.3 起不带插件，装好程序是"空面板"；这里把下载入口放在
        与「打开插件目录」相邻的位置，用户不必去翻 README。
        """
        url = core_defaults.PLUGIN_REPO
        while True:
            try:
                os.startfile(url)      # ShellExecute：交给默认浏览器
                self.note('已打开插件库：%s' % url)
                return
            except Exception as e:
                if not self._open_failed('插件库页面', e):
                    return

    def _plugins_readonly_notice(self):
        self.dialog('需要管理员权限',
                    '这项改动需要管理员权限。\n'
                    '请右键程序图标，以管理员身份重新打开后再试。',
                    [('知道了', True)])

    def on_add_plugin(self):
        """选一个规范 .zip 插件包，校验通过后安装并让守护下一轮重载。"""
        if self.probe:
            return
        if self.plugins_ro:
            self._plugins_readonly_notice()
            return
        while True:
            path = filedialog.askopenfilename(
                parent=self.parent(), title='选择插件文件',
                filetypes=[('插件文件', '*.zip'), ('所有文件', '*.*')])
            if not path:
                return
            try:
                info = plugin_package.inspect_zip(path)
                break
            except Exception as e:
                self.note('插件包校验失败：%r' % e)
                # 「重新选择」回到文件框，「取消」结束——不给裸「确定」
                if not self.dialog('这个文件不能用',
                                   '选中的文件不是有效的插件文件。'
                                   '请确认文件完整后重试，或换一个文件。',
                                   [('重新选择', True), ('取消', False)]):
                    return
        overwrite = False
        # 装之前把"这是谁做的、要碰什么、包有没有被换过"摆给用户看。
        # 插件运行在管理员进程内，这一屏是用户唯一能判断来源的机会。
        if not self.confirm('安装这个插件？',
                            plugin_package.describe_install(info),
                            '安装'):
            return
        if os.path.isdir(os.path.join(PLUGINS_DIR, info['id'])):
            overwrite = self.confirm(
                '已安装过这个插件',
                '同名插件已经装过了。\n'
                '继续安装会先备份旧版本，之后仍可找回。要继续吗？',
                '覆盖安装')
            if not overwrite:
                return
        while True:
            try:
                result = plugin_package.install_zip(
                    path, PLUGINS_DIR, base=BASE, overwrite=overwrite)
                plugin_package.notify_reload(BASE)
                break
            except Exception as e:
                self.note('安装插件失败：%r' % e)
                if not self._error('安装未完成',
                                   '插件没能安装。请确认文件完整后重试，详情可查看日志。',
                                   can_retry=True):
                    return
        self.reload_registry()
        msg = '插件已安装，现在就能在列表里启用它。'
        if result['replaced']:
            msg += '\n\n旧版本已备份，之后可以找回。'
        self.dialog('安装完成', msg, [('好', True)])

    def switch_of(self, key):
        return self._setting_switches.get(key)

    def on_setting_bool(self, entry, spec, sw):
        if sw is None:
            return
        value = bool(sw.value)
        if not self.write_setting(entry, spec, value):
            sw.set_value(not value)

    def write_setting(self, entry, spec, value):
        """单项写盘：只改这个叶子键，其它键保持不动。失败要把控件状态回滚。"""
        if self.readonly:
            return False
        allowed, why = runtime_mode.setting_allowed(spec.get('key'))
        if not allowed:
            self.dialog('此设置不可用', '%s\n\n%s' % (why, '切回管理员模式后'
                                                     '可修改这项设置。'),
                        [('知道了', True)])
            return False
        try:
            cfg = load_cfg()
            cfg_set_path(cfg, spec['key'], value)
            save_cfg(cfg)
            return True
        except Exception as e:
            self.note('保存设置失败：%r' % e)
            self._error('未能保存',
                        '设置没能保存。请检查是否有写入权限后重试，详情可查看日志。')
            return False

    def on_delete_plugin(self, entry):
        """把插件目录移进备份区（不硬删），再通知守护热重载。"""
        if self.probe:
            return
        if self.plugins_ro:
            self._plugins_readonly_notice()
            return
        # v2.11.3：本体不再附带插件，卸载后想再用去插件库重装即可，
        # 不再有"内置插件卸载后要重装程序"这条提示。
        if not self.confirm('卸载「%s」？' % entry.name,
                            '卸载后这个插件会停止工作，文件会先备份而不是直接删除，'
                            '之后可以找回。要卸载吗？',
                            '卸载'):
            return
        while True:
            try:
                plugin_package.remove_plugin(entry.id, PLUGINS_DIR, base=BASE)
                plugin_package.notify_reload(BASE)
                break
            except Exception as e:
                self.note('卸载插件失败：%r' % e)
                if not self._error('未能卸载',
                                   '插件没能卸载，可能正在被占用。请稍后重试，详情可查看日志。',
                                   can_retry=True):
                    return
        self.reload_registry()
        self.dialog('已卸载', '插件已卸载并备份，之后可以找回，列表已更新。',
                    [('好', True)])

    def reload_registry(self):
        """装/卸之后重读注册表：主页面行数与开关都跟着变。

        不整体重启面板进程，只重建控件；vars 必须重建成新的 BooleanVar，
        否则旧开关被 destroy 后仍引用旧变量，拨动时写不到 config.json。
        """
        self.hide_tips()
        self.entries_all = plugin_entries()
        self.runtime_state = read_plugin_states()
        # v2.19.0：普通用户模式跳过的 requires_admin 插件仍要露一行——
        # 「需管理员，已跳过」是状态说明，不是加载失败，不能从界面消失。
        self.entries = [e for e in self.entries_all
                        if e.status in (plugin_host.STATUS_OK,
                                        plugin_host.STATUS_NEEDS_ADMIN)
                        and e.home]
        self.entries.sort(key=lambda e: (e.order, e.id))
        cfg = effective_cfg(entries=self.entries_all)
        self.vars = {}
        for entry in self.entries:
            self.vars[entry.id] = tk.BooleanVar(
                self.root, value=plugin_switch_value(entry, cfg))
        self.rebuild()


# ---------------- 无窗口自检 / 布局检查 ----------------

def self_check():
    enable_dpi_awareness()
    dpi = system_dpi()
    wa = work_area()
    lines = [
        'OK',
        'BASE=%s' % INSTALL_BASE,
        'INSTALL_BASE=%s' % INSTALL_BASE,
        'DATA_DIR=%s' % DATA_DIR,
        'mode=%s intent=%s status=%s' % (
            runtime_mode.get_mode(), runtime_mode.intent_text(),
            runtime_mode.status_text()),
        'token_admin=%s' % is_admin(),
        'log_dir_writable=%s' % dir_writable(DATA_DIR),
        'DPI_MODE=%s' % DPI_MODE,
        'real_dpi=%d (96 means still virtualized => blurry)' % dpi,
        'scale=%.2f' % (dpi / 96.0),
        'work_area=%dx%d' % (wa[2], wa[3]),
        'frozen=%s' % getattr(sys, 'frozen', False),
        'version=%s' % VERSION,
        'exe_bytes=%d' % (os.path.getsize(sys.executable) if getattr(sys, 'frozen', False) else 0),
        # 装在 Program Files 时这里通常是 False：面板要么提权，要么功能置灰
        'cfg_writable=%s' % can_write_config(),
        'elevated=%s' % is_admin(),
    ]
    try:
        entries = plugin_entries()
        cfg = effective_cfg(entries=entries)
        lines.append('AB=%s ACE=%s THROTTLE=%s' % (
            cfg.get('afterburner_enabled'),
            cfg['ace_cleanup'].get('enabled'),
            cfg['ace_throttle'].get('enabled')))
        lines.append('theme=%s' % cfg.get('ui_theme', 'light'))
        # 主页面显示的功能行 = 加载成功且 home=true 的插件，名字取自 manifest
        lines.append('features=%s' % '|'.join(
            e.name for e in entries
            if e.status == plugin_host.STATUS_OK and e.home))
        _skin, _appearance = skins.resolve(cfg)
        # 入口固定：右上角「设置」→ 同窗换页（v2.17.0 起没有字标菜单那条路）。
        lines.append('second_level=set_button')
        lines.append('palette=%s/%s' % (_skin.id, _appearance))
        _size = ui_size_from_cfg(cfg)
        lines.append('ui_size=%s zoom=%.2f' % (_size, UI_SIZE_ZOOM[_size]))
        # 注册表全景：id:状态，自检时一眼能看出哪个插件没加载起来
        lines.append('plugins=%s' % (','.join(
            '%s:%s' % (e.id, e.status) for e in entries) or 'none'))
        lines.append('plugins_dir=%s exists=%s' % (
            PLUGINS_DIR, os.path.isdir(PLUGINS_DIR)))
        lines.append('plugins_state=%s' % os.path.isfile(STATE_FILE))
        lines.append('menu_entry=label:设置')
        lines.append('plugin_actions=add:plus,row:chev_r,inline_open edit=%s'
                     % plugin_package.plugins_writable(PLUGINS_DIR))
        lines.append('plugin_package=%s' % plugin_package.FORMAT_ID)
        lines.append('icons=%s' % ','.join(
            '%s:%s' % (n, os.path.isfile(p)) for n, p in
            (('light', ICON_LIGHT), ('dark', ICON_DARK))))
    except Exception as e:
        lines.append('CFG_FAIL=%r' % (e,))
    lines.append('guard=%s' % guard_state())
    try:
        r = tk.Tk()
        r.geometry('1x1+0+0')
        r.attributes('-alpha', 0.0)
        r.update()
        fam = pick_family(r)
        f = tkfont.Font(r, family=fam, size=10)
        r.tk.call('tk', 'scaling', dpi / 72.0)
        lines.append('tkinter=%s font=%s font_px=%d' % (tk.TkVersion, fam, f.metrics('linespace')))
        set_window_icons(r, ICON_LIGHT)
        wi = get_window_icons(r)
        lines.append('window_icons=small:%s,big:%s' % wi)
        lines.append('icon_files=%s' % ','.join(
            '%s:%s' % (n, os.path.isfile(p)) for n, p in
            (('light', ICON_LIGHT), ('dark', ICON_DARK))))
        r.destroy()
        lines.append('TK_WINDOW_OK=True')
    except Exception as e:
        lines.append('TK_WINDOW_FAIL=%r' % (e,))
    _write_check_file(SELFCHECK, lines, 'settings_selfcheck.txt')


def _write_check_file(path, lines, name):
    """自检输出落盘：数据目录不可写时退到桌面，仍失败也只打印不抛异常。"""
    text = '\n'.join(lines) + '\n'
    for target in (path, os.path.join(os.environ.get('USERPROFILE', ''),
                                      'Desktop', name)):
        if not target:
            continue
        try:
            os.makedirs(os.path.dirname(target) or '.', exist_ok=True)
            with open(target, 'w', encoding='utf-8') as f:
                f.write(text)
            return target
        except Exception:
            continue
    try:
        print(text)
    except Exception:
        pass
    return ''


def layout_check():
    """模拟 96/120/144/168/192/240 DPI，检查控件是否溢出窗口。"""
    enable_dpi_awareness()
    lines = ['OK', 'DPI_MODE=%s' % DPI_MODE]
    try:
        root = tk.Tk()
        root.attributes('-alpha', 0.0)
        app = App(root, probe=True)

        def overflow(base):
            rx, ry = base.winfo_rootx(), base.winfo_rooty()
            w, h = base.winfo_width(), base.winfo_height()
            bad = []
            for c in walk(base):
                try:
                    x = c.winfo_rootx() - rx
                    y = c.winfo_rooty() - ry
                    cw, ch = c.winfo_width(), c.winfo_height()
                    if cw > 1 and ch > 1 and (x + cw > w + 2 or y + ch > h + 2):
                        bad.append('%s(%d,%d,%d,%d)' % (
                            c.winfo_class(), x, y, cw, ch))
                except Exception:
                    pass
            return w, h, bad

        def scan(size):
            # v2.12.0：窗口大小三档都要量。persist=False：自检不改用户配置。
            app.set_ui_size(size, persist=False)
            for dpi in (96, 120, 144, 168, 192, 240):
                app.apply_dpi(dpi)
                root.update_idletasks()
                root.update()
                # 列表页 + 设置页各量一次：两页共用同一个窗口，谁溢出都要报出来。
                # v2.18.0 删掉齿轮浮层菜单后，这里原来那套「菜单在屏内 / 逐行不越界」
                # 的量测随之退役——第二级已经不是一个浮层，而是同一扇窗的另一页。
                w, h, bad = overflow(root)
                app.toggle_pane()
                root.update_idletasks()
                root.update()
                # 设置页量它的页内容器（Canvas 的 wrap Frame）：窗口本身不裁
                # 设置页内容，滚轮视口才承接超高；拿 root 量会把视口内正常
                # 滚动的内容误报成溢出。
                sw_, sh_, sbad = overflow(app.set_inner)
                app.toggle_pane()
                root.update_idletasks()
                root.update()
                lines.append(
                    'size=%s dpi=%-3d scale=%.2f win=%dx%d overflow=%d '
                    'set=%dx%d soverflow=%d font_px=%-3d plugins=%d %s'
                    % (size, dpi, dpi / 96.0 * app.ui_zoom, w, h, len(bad),
                       sw_, sh_, len(sbad),
                       app.f_body.metrics('linespace'), len(app.entries),
                       ';'.join((bad + sbad)[:3])))
                for e in app.entries:
                    if e.status != plugin_host.STATUS_OK or not e.settings:
                        continue
                    # v2.19.5：插件设置只剩行内展开，展开后整体重建，
                    # 溢出由上面主板的 overflow 扫描覆盖。
                    app.inline_open = e.id
                    app.rebuild()
                    root.update_idletasks()
                    root.update()
                    lines.append('inline_settings=%s size=%s dpi=%d items=%d'
                                 % (e.id, size, dpi, len(e.settings)))

        # v2.23.0：三套内置配色共用一套骨架与尺寸，逐套扫一遍，
        # 确认配色切换不会把窗口撑破（persist=False，不改用户配置）。
        for _pal in skins.BUILTIN:
            app.apply_skin(skins.Skin(_pal), persist=False)
            lines.append('pass palette=%s' % _pal['id'])
            for _size in tuple(k for k, _l, _z in UI_SIZES):
                scan(_size)
        root.destroy()
    except Exception as e:
        lines[0] = 'FAIL'
        lines.append('ERROR=%r' % (e,))
    _write_check_file(LAYOUTCHECK, lines, 'layout_check.txt')


def _fatal(text):
    """启动期错误（非法模式 / 数据目录不可用）：弹一次系统框并打印。"""
    try:
        ctypes.windll.user32.MessageBoxW(0, text, 'WBOX', 0x10)
    except Exception:
        pass
    try:
        print(text)
    except Exception:
        pass


def main(mode=None):
    global READONLY
    # 模式必须在 import panel_env 之前设定；正常路径由 abg_main 完成。
    # 直接跑本文件时用 argv 兜底，非法值明确报错退出，不猜 admin。
    if mode is not None:
        try:
            runtime_mode.set_mode(mode)
        except runtime_mode.ModeError as e:
            _fatal(str(e))
            return 2
    else:
        err = runtime_mode.set_from_argv()
        if err:
            _fatal(err)
            return 2
    _env_err = panel_env.ensure_data_dir()
    if _env_err:
        _fatal(_env_err)
        return 1
    args = sys.argv[1:]
    if '--self-check' in args:
        self_check()
        return
    if '--layout-check' in args:
        layout_check()
        return
    # 单实例：重复启动时通知已有面板弹出并立即退出。必须赶在提权重开之前，
    # 否则重复副本会再弹一次 UAC；也赶在建 Tk 窗口之前，避免第二枚托盘图标。
    if not panel_single_instance():
        return 0
    # 默认目录装在 Program Files 下时，普通用户改不了 config.json：先自我提权重开；
    # 用户拒绝 UAC（或提权后仍不可写）才退回"功能置灰 + 状态行提示需要管理员权限"。
    if not can_write_config():
        # 只有「管理员模式 + 未提权」才自动提权；普通用户模式的用户明确
        # 选择了不碰系统，再弹 UAC 就把模式意图推翻了。
        if runtime_mode.is_admin_mode() and not is_admin() \
                and elevate_settings(args):
            return 0
        READONLY = True
    enable_dpi_awareness()
    # 上一次安装（换入过程中断电/被杀）留下的现场先收干净：面板可能正是断电
    # 之后第一个启动的东西，不能等下一次装插件才处理。失败静默，只影响"能不能
    # 自动挽回"，不影响面板打开。普通用户模式写不了安装目录，直接跳过。
    if runtime_mode.feature_allowed('plugin_manage'):
        try:
            plugin_package.recover(PLUGINS_DIR, base=BASE, log=lambda m: None)
        except Exception:
            pass
    root = tk.Tk()
    App(root)
    root.mainloop()
    return 0


if __name__ == '__main__':
    main()
