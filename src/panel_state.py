# -*- coding: utf-8 -*-
"""面板的配置读写与系统状态查询（视图模型层，不含界面代码）。

三条口径与守护保持一字不差：
  1. 配置合并三段：内核 DEFAULTS -> 各插件 DEFAULT_CONFIG -> 用户 config.json
     （plugin_host.merge_defaults，纯函数，不改入参）。
  2. 开关写回只改自己那一段，绝不把插件其它参数抹掉（with_defaults）。
  3. 守护状态只信心跳管道（guard_beat.read_status），不兜底查进程列表。

2026-11 审查项 ⑨：从 settings_gui.py 拆出。App 只负责画，判断都在这里。
"""
import csv
import json
import os
import shutil
import subprocess
import sys
import winreg

from tkinter import font as tkfont

import core_defaults
import guard_beat
import panel_env
import plugin_api
import plugin_host
import runtime_mode
from win_env import NOWIN, ps_run

BASE = panel_env.BASE
CFG = panel_env.CFG
LOG = panel_env.LOG
PID_FILE = panel_env.PID_FILE
STOP_FILE = panel_env.STOP_FILE
STATE_FILE = panel_env.STATE_FILE
PLUGINS_DIR = panel_env.PLUGINS_DIR
TASK = panel_env.TASK
TASKLIST = panel_env.TASKLIST
UI_SIZE_ZOOM = panel_env.UI_SIZE_ZOOM
DEFAULT_UI_SIZE = panel_env.DEFAULT_UI_SIZE

# ---- 配置读写 ----
def load_cfg():
    """读配置；首次运行还没有 config.json 时返回空配置。

    只吞 FileNotFoundError：这是普通用户模式空数据目录的**正常初始状态**，
    保存流程会据此从 {} 起写第一份配置。权限/坏 JSON 必须继续抛给调用方，
    否则会把「配置损坏」伪装成「配置为空」并在下次保存时覆盖掉用户设置。
    """
    try:
        with open(CFG, 'r', encoding='utf-8-sig') as f:
            return json.load(f)
    except FileNotFoundError:
        return {}


def save_cfg(cfg):
    """写配置。先留一份 .bak 再覆盖：面板一保存就是全量重写，写坏了没有回滚点。

    .bak 只在本次保存前已存在 config.json 时生成，且只保留上一版（不累积）。
    """
    if os.path.exists(CFG):
        try:
            shutil.copy2(CFG, CFG + '.bak')
        except OSError:
            pass
    tmp = CFG + '.tmp'
    with open(tmp, 'w', encoding='utf-8') as f:
        json.dump(cfg, f, ensure_ascii=False, indent=2)
    os.replace(tmp, CFG)


def ensure_cfg_file():
    """确保 config.json 存在，供「编辑配置文件」首次运行使用。返回 (ok, 原因)。

    只在**文件不存在**时原子创建仅含 `{}` 的初始配置：临时文件写好后用
    os.rename（Windows 上目标已存在会失败）落位，既不留下半截文件，也绝不
    覆盖已存在的配置——坏 JSON 也保持原样，交给用户/编辑器修，不能因为
    想打开它就把内容冲成空对象。
    """
    try:
        if os.path.exists(CFG):
            return True, ''
    except OSError as e:
        return False, repr(e)
    tmp = CFG + '.tmp'
    try:
        parent = os.path.dirname(CFG)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(tmp, 'w', encoding='utf-8') as f:
            f.write('{}')
        try:
            os.rename(tmp, CFG)
        except FileExistsError:
            # 并发下另一个实例刚创建：保留它写的内容，丢弃本次临时文件。
            try:
                os.remove(tmp)
            except OSError:
                pass
        return True, ''
    except OSError as e:
        try:
            if os.path.exists(tmp):
                os.remove(tmp)
        except OSError:
            pass
        return False, '%s' % (e,)


def ui_size_from_cfg(cfg=None):
    """配置里的 ui_size -> 三档之一，坏值/缺键一律回落默认「小」。

    读配置失败不能拦住面板启动：外观是纯展示偏好，拿不到就当默认，
    和 skins.resolve() 对坏配色的处理口径一致。
    """
    if not isinstance(cfg, dict):
        try:
            cfg = load_cfg()
        except Exception:
            cfg = {}
    key = str(cfg.get('ui_size') or '').strip().lower()
    return key if key in UI_SIZE_ZOOM else DEFAULT_UI_SIZE


# 插件状态点的三种挂法（v2.15.0；v2.21.0 恢复）：
#   row   行内——版本号左侧一枚点，六行排成一条竖线
#   badge 角标——图标右上角，不占行尾宽度
#   off   不显示——判定照旧跑，只是不画
PLUGIN_DOT_MODES = ('row', 'badge', 'off')
DEFAULT_PLUGIN_DOT = 'row'


def plugin_dot_from_cfg(cfg=None):
    """配置里的 ui_plugin_dot -> 三档之一，坏值/缺键回落默认「行内」。

    和 ui_size_from_cfg() 同一套口径：外观是纯展示偏好，读不到就当默认，
    绝不因为一个坏键拦住面板启动。v2.20.0 曾把三选行删掉、改为固定行内，
    v2.21.0 按用户要求恢复；老配置里残留的 ui_plugin_dot 直接生效。
    """
    if not isinstance(cfg, dict):
        try:
            cfg = load_cfg()
        except Exception:
            cfg = {}
    key = str(cfg.get('ui_plugin_dot') or '').strip().lower()
    return key if key in PLUGIN_DOT_MODES else DEFAULT_PLUGIN_DOT


# ---- 三段合并 / 点路径 / 开关读写 ----
def load_config_raw():
    """读 config.json 的原始内容；不存在 / 解析失败时返回 {}。

    面板不能因为"配置文件还没生成"就打不开：缺配置时下面按内核默认值显示，
    与守护首次启动的行为一致（守护那边同样回落 {} 再走默认值）。
    """
    try:
        return load_cfg()
    except (OSError, ValueError):
        return {}


def plugin_entries(log_func=None):
    """面板用的插件注册表（只读发现 + 加载，绝不写 plugins_state.json）。

    用 plugin_host.load_registry 而不是 discover：面板要拿 plugin 实例上的
    gui_state / gui_toggle 默认实现，discover 只解析 manifest、不 import 代码。
    """
    return plugin_host.load_registry(
        BASE, plugins_dir=PLUGINS_DIR, log_func=log_func or (lambda m: None))


def effective_cfg(cfg=None, entries=None):
    """三段合并后的配置：内核默认值 -> 各插件 DEFAULT_CONFIG -> 用户 config.json。

    口径必须与守护完全一致（design\\plugin-arch.md 4.3）：面板显示「开」而守护
    因为缺段按默认值跑「关」，是最招人烦的一类老坑。合并本身由
    plugin_host.merge_defaults() 完成，纯函数，不改任何入参。
    """
    cfg = load_config_raw() if cfg is None else cfg
    if entries is None:
        entries = plugin_entries()
    return plugin_host.merge_defaults(core_defaults.DEFAULTS, entries, cfg)


def with_defaults(cfg, key, defaults):
    """写回前把功能段补齐，避免只写一个 enabled 把其它参数抹掉。"""
    seg = dict(defaults)
    if isinstance(cfg.get(key), dict):
        seg.update(cfg[key])
    cfg[key] = seg
    return seg


def cfg_get_path(cfg, key, default=None):
    """按点路径取值：'ace_throttle.enabled' -> cfg['ace_throttle']['enabled']。"""
    cur = cfg
    for part in key.split('.'):
        if not isinstance(cur, dict) or part not in cur:
            return default
        cur = cur[part]
    return cur


def cfg_set_path(cfg, key, value):
    """按点路径写值，父段不存在就建。

    只写用户改的那一个叶子键，**不把整段默认值固化进 config.json**：
    段内其它键继续走插件的默认值，插件升级默认值（如弹窗保护名单）时
    对老配置依然生效。这正是 with_defaults() 的相反取舍——那个用于开关，
    开关要保证"关掉一整段"时其它键还在；这里是单项写入，不缺段就不补。
    """
    parts = key.split('.')
    cur = cfg
    for part in parts[:-1]:
        nxt = cur.get(part)
        if not isinstance(nxt, dict):
            nxt = {}
            cur[part] = nxt
        cur = nxt
    cur[parts[-1]] = value
    return value


def plugin_switch_state(entry, cfg):
    """读某个插件开关的当前值。

    优先用插件自己的 `gui_state()`（比如 ace 是「清理 + 限速两段都为真才算开」，
    这条语义只有它自己知道）；插件没继承基类或实现抛异常时，按 manifest.toggle
    声明的路径全部为真来兜底——面板不能因为一个坏插件就整页打不开。
    """
    fn = getattr(entry.plugin, 'gui_state', None)
    if callable(fn):
        try:
            return bool(fn(cfg))
        except Exception:
            pass
    paths = [p for p in entry.toggle if isinstance(p, str) and p]
    if not paths:
        return False
    for path in paths:
        if not bool(plugin_api.cfg_get_path(cfg, path, False)):
            return False
    return True


def plugin_switch_write(entry, cfg, on):
    """把开关写进 cfg（内存里），落盘由调用方统一 save_cfg()。

    同样优先用插件的 `gui_toggle()`（ace 要同时写 ace_cleanup.enabled 与
    ace_throttle.enabled 两处），异常/缺失时按 manifest.toggle 逐条写。
    返回 True 表示至少写入了一个路径。
    """
    fn = getattr(entry.plugin, 'gui_toggle', None)
    if callable(fn):
        try:
            return bool(fn(cfg, bool(on)))
        except Exception:
            pass
    wrote = False
    for path in [p for p in entry.toggle if isinstance(p, str) and p]:
        if plugin_api.cfg_set_path(cfg, path, bool(on)):
            wrote = True
    return wrote



# ---- 守护状态查询 ----
def guard_state():
    if not os.path.isfile(PID_FILE):
        return '未运行'
    try:
        with open(PID_FILE, 'r', encoding='ascii') as f:
            pid = int(f.read().strip())
    except Exception:
        return '未运行'
    if pid == os.getpid():
        return '未运行'
    try:
        r = subprocess.run([TASKLIST, '/FI', 'PID eq %d' % pid, '/FO', 'CSV', '/NH'],
                           creationflags=NOWIN, stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL, timeout=10)
        out = r.stdout.decode('utf-8', 'replace')
        if str(pid) in out and ('WBOX' in out or 'pythonw' in out):
            return '运行中 (pid %d)' % pid
        return '未运行（pid 文件残留）'
    except Exception:
        return '状态未知'


# 心跳管道里会话白话对照表：面板只说人话，不透出 idle/grace 这类内部值。
SESSION_TEXT = {
    'idle': '空闲待命',
    'active': '游戏中',
    'grace': '游戏刚退出',
}


def guard_running(st=None):
    """心跳连得上就算活着——和短状态同一口径，只回答是/否。

    设置页的启停按钮要判断该显示「启动」还是「停止」，别再各写一份判断：
    两处口径一旦分叉，就会出现「状态说没运行、按钮却让你停止」。
    st 由调用方传入时不再重复连管道（一次刷新只读一次心跳）。
    """
    if st is None:
        st = guard_beat.read_status()
    return isinstance(st, dict) and bool(st.get('pid'))


def short_guard_state(probe=False, st=None, reason=None):
    """菜单右侧只放两三个字的状态提示，长 pid 不挤占名称列。

    v2.5.0 起状态来源是守护的心跳管道（连得上 = 真活着，比 guard.pid 文件
    可靠——pid 文件只能证明"曾经写过"）。读不到就明说「守护没在运行」，
    不再兜底去查进程列表：心跳挂了本身就是要让用户看见的状态。

    v2.11.3：心跳里带进程事件通道状态。事件不可用时不是「守护坏了」，
    但优化确实没生效，所以状态行追加「轮询兜底」——"进程在"和"全功能在"
    必须能一眼分开（旧版守护没有该字段，按老文案显示，不误报降级）。

    v2.16.0：st 可由调用方传入。设置页一次刷新要问三件事（状态/诊断/启停），
    每件各连一次管道就是三次 400 ms 预算，白白拖慢页面响应。
    """
    if probe:
        return '（自检）'
    if st is None:
        st, reason = guard_beat.read_status_detail()
    if isinstance(st, dict) and st.get('pid'):
        parts = ['运行中']
        text = SESSION_TEXT.get(str(st.get('session') or ''), '')
        if text:
            parts.append(text)
        ev = st.get('events')
        if isinstance(ev, dict) and ev.get('mode') == 'poll':
            parts.append('轮询兜底')
        return ' · '.join(parts)
    # v2.19.0：跨模式/权限不足不能伪装成「没运行」——原因代码直接翻成人话。
    return guard_beat.reason_text(reason)


def guard_diagnostics(st=None, reason=None):
    """设置页用：(进程事件, 插件健康, 补充说明)。

    值只放短词（等宽小字列不能撑开），需要解释的整句走 note 单独一行换行显示。
    心跳读不到时：确实没起 → 「未运行」；权限/超时 → 「无法读取」并给出原因，
    绝不把「读不到」伪装成「没运行」。
    """
    if st is None:
        st, reason = guard_beat.read_status_detail()
    if not (isinstance(st, dict) and st.get('pid')):
        if reason and reason != 'not_running':
            return '无法读取', '无法读取', guard_beat.reason_text(reason)
        return '未运行', '未运行', ''
    note = ''
    ev = st.get('events')
    if isinstance(ev, dict):
        mode = ev.get('mode')
        if mode == 'event':
            ev_text = '事件驱动'
        elif mode == 'poll':
            ev_text = '轮询兜底'
            note = str(ev.get('hint') or '进程事件监听不可用，当前使用轮询')
            wakes = ev.get('wakes')
            if isinstance(wakes, int) and wakes > 0:
                note += '（已用事件唤醒 %d 次）' % wakes
        else:
            ev_text = '未上报'
    else:
        ev_text = '未上报'
    plugs = st.get('plugins') if isinstance(st.get('plugins'), list) else []
    # needs_admin 是普通用户模式的主动跳过，不是「未加载」；插件行已经
    # 单独显示「需管理员，已跳过」，健康统计再算进去就自相矛盾。
    bad = [p for p in plugs
           if isinstance(p, dict)
           and p.get('status') not in ('ok', 'degraded', 'needs_admin')]
    deg = [p for p in plugs
           if isinstance(p, dict) and p.get('status') == 'degraded']
    if bad:
        p_text = '%d 个未加载' % len(bad)
    elif deg:
        p_text = '%d 个运行异常' % len(deg)
    elif plugs:
        p_text = '全部正常'
    else:
        p_text = '无插件'
    return ev_text, p_text, note


def _pid_alive(pid):
    """任务列表里是否有一个**恰好等于 pid** 的本程序/解释器进程。

    v2.19.0：原实现用 `str(pid) in out` 做子串匹配，pid=12 会命中 123、
    1234，甚至命中内存占用列；这里按 CSV 的 PID 列做精确整数比较。
    失败语义不变：任何异常/查不到都返回 False（探测只用于提示，不参与判定）。
    """
    try:
        want = int(pid)
        r = subprocess.run([TASKLIST, '/FI', 'PID eq %d' % want,
                            '/FO', 'CSV', '/NH'], creationflags=NOWIN,
                           stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL, timeout=10)
        out = r.stdout.decode('utf-8', 'replace')
        for row in csv.reader(out.splitlines()):
            if len(row) < 2:
                continue
            try:
                row_pid = int(row[1].strip())
            except (TypeError, ValueError):
                continue
            if row_pid != want:
                continue
            name = os.path.basename(row[0].strip()).lower()
            if name in ('wbox.exe', 'pythonw.exe', 'python.exe'):
                return True
        return False
    except Exception:
        return False


def _other_mode_pid():
    """另一模式 pid 文件的兜底探测：跨完整性级别读心跳会被拒，但 pid 文件
    通常可读。只用于提示「另一边可能在跑」，绝不当作本模式的 running。"""
    if runtime_mode.is_user():
        path = os.path.join(panel_env.INSTALL_BASE, 'guard.pid')
    else:
        path = os.path.join(runtime_mode.user_data_root(), 'guard.pid')
    try:
        with open(path, 'r', encoding='ascii') as f:
            pid = int(f.read().strip())
    except Exception:
        return 0
    return pid if _pid_alive(pid) else 0


def other_mode_guard():
    """另一运行模式的守护快照（只用于提示，不参与 running 判定）。

    retry_missing=False：这条探测纯属提示，另一模式没在跑时不值得把 120 ms
    预算睡满。v2.19.4 前它每次调用都空转满预算，而 guard_snapshot() 又在
    设置页的 UI 线程上调用，表现为「面板每 2 秒顿一下、打开设置更明显」。
    """
    try:
        st, _why = guard_beat.read_status_detail(
            runtime_mode.other_pipe_name(), deadline_ms=120,
            retry_missing=False)
    except Exception:
        st = None
    if isinstance(st, dict) and st.get('pid'):
        return st
    pid = _other_mode_pid()
    return {'pid': pid} if pid else None


def guard_snapshot(probe=False):
    """一次读心跳，交出设置页要的全部答案（v2.16.0）。

    字段：running（启停按钮用）/ state（状态行）/ events、plugins、note
    （诊断两行 + 补充说明）/ reason（读不到的原因代码）/ other_mode（另一
    模式的守护是否在跑）。设置页每 2 秒刷一次，只连一次主管道。
    """
    st, reason = guard_beat.read_status_detail()
    ev, pl, note = guard_diagnostics(st, reason)
    other = other_mode_guard() if not probe else None
    if other:
        tip = ('检测到%s的守护正在运行（或残留 pid）；两个模式的数据与管道'
               '互相隔离，这里显示的是当前模式自己的状态。'
               % runtime_mode.intent_text(
                   runtime_mode.MODE_USER if runtime_mode.is_admin_mode()
                   else runtime_mode.MODE_ADMIN))
        note = (note + '\n' + tip).strip() if note else tip
    return {'running': guard_running(st),
            'state': short_guard_state(probe, st, reason),
            'events': ev, 'plugins': pl, 'note': note,
            'reason': reason or '', 'other_mode': bool(other)}


_RUN_KEY = r'Software\Microsoft\Windows\CurrentVersion\Run'
_RUN_VALUE = 'WBOX'


def _user_autostart_cmd():
    """HKCU Run 里写的启动命令：当前用户、普通模式、无窗口守护。"""
    cmd = [sys.executable]
    if not getattr(sys, 'frozen', False):
        script = os.path.abspath(sys.argv[0] or '')
        if not (os.path.isfile(script) and script.lower().endswith('.py')):
            script = os.path.join(panel_env.INSTALL_BASE, 'abg_main.py')
        cmd.append(script)
    cmd.extend(runtime_mode.USER_GUARD_ARGS)
    return subprocess.list2cmdline(cmd)


def _split_windows_cmdline(text):
    """按 Windows 规则拆命令行；语义在 runtime_mode（卸载器共用同一份）。"""
    return runtime_mode.split_windows_cmdline(text)


def _user_autostart_problem(value):
    """HKCU Run 值与当前程序/普通模式守护是否一致；空串表示有效。

    v2.19.0：只判「值非空」会把换过安装目录、或旧版本写下的管理员自启
    当成开着——用户以为开机有守护，实际启动的是不存在的旧路径。
    """
    argv = _split_windows_cmdline(value)
    if not argv:
        return '启动命令为空'
    target = os.path.normcase(os.path.abspath(argv[0]))
    current = os.path.normcase(os.path.abspath(sys.executable))
    if target != current:
        return '启动目标不是当前程序（%s）' % argv[0]
    low = [str(a).lower() for a in argv[1:]]
    if '--guard' not in low:
        return '启动命令缺少 --guard'
    mode = ''
    for i, arg in enumerate(low):
        if arg.startswith('--mode='):
            mode = arg.split('=', 1)[1]
        elif arg == '--mode' and i + 1 < len(low):
            mode = low[i + 1]
    if mode != 'user':
        return '启动命令缺少 --mode=user'
    return ''


def autostart_detail():
    """返回 (是否开启, 无法查询/失效的原因)。用户模式读 HKCU Run，管理员模式读计划任务。"""
    if runtime_mode.is_user():
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY) as k:
                value, _typ = winreg.QueryValueEx(k, _RUN_VALUE)
        except FileNotFoundError:
            return False, ''
        except OSError as e:
            return False, '无法读取当前用户的开机自启设置：%s' % (e,)
        raw = str(value or '').strip()
        if not raw:
            return False, ''
        problem = _user_autostart_problem(raw)
        if problem:
            return False, ('当前用户的开机自启项已失效：%s。'
                           '请关闭后重新开启以写入当前程序。' % problem)
        return True, ''
    try:
        rc, out = ps_run(
            "$t=Get-ScheduledTask -TaskName '%s'; "
            "if ($t.Settings.Enabled -and ($t.Triggers | Where-Object {$_.Enabled})) "
            "{ 'on' } else { 'off' }" % TASK)
    except Exception as e:
        return False, '无法查询计划任务：%r' % (e,)
    if rc != 0:
        text = (out or '').strip().splitlines()
        return False, '无法查询计划任务：%s' % (
            text[0][:80] if text else '错误码 %d' % rc)
    return out.strip().lower().endswith('on'), ''


def autostart_state():
    """「开机自动启动」是否生效。查询失败按未开启，但原因由 autostart_detail 给出。"""
    return autostart_detail()[0]


def set_autostart(on):
    """开/关「开机自动启动」。

    管理员模式：只切计划任务触发器（v2.16.0：禁用整个任务会让手动启动也失效）。
    普通用户模式：只写 HKCU\\...\\Run，绝不碰机器级计划任务。
    """
    if runtime_mode.is_user():
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY, 0,
                                winreg.KEY_SET_VALUE) as k:
                if on:
                    winreg.SetValueEx(k, _RUN_VALUE, 0, winreg.REG_SZ,
                                      _user_autostart_cmd())
                else:
                    try:
                        winreg.DeleteValue(k, _RUN_VALUE)
                    except FileNotFoundError:
                        pass
            return 0, ''
        except OSError as e:
            return 1, '写入当前用户开机自启失败：%s' % (e,)
    flag = 'true' if on else 'false'
    return ps_run(
        "$t=Get-ScheduledTask -TaskName '%s'; "
        "if (-not $t.Settings.Enabled) { Enable-ScheduledTask -TaskName '%s' | Out-Null }; "
        "$t=Get-ScheduledTask -TaskName '%s'; "
        "$t.Triggers | ForEach-Object { $_.Enabled = $%s }; "
        "Set-ScheduledTask -TaskName '%s' -Trigger $t.Triggers | Out-Null"
        % (TASK, TASK, TASK, flag, TASK))


def start_guard():
    """立刻启动守护。返回 (rc, 输出)，rc=0 才算发出去了。

    管理员模式：走计划任务（Highest，与旧版一致）。
    普通用户模式：绝不调用计划任务，直接以当前用户起 `--guard --mode=user`；
    先查心跳避免重复拉起同模式守护。

    v2.16.0：任务被禁用时先启用再启动。禁用只可能是老版本"关掉开机自启"
    留下的状态，不代表用户此刻不想让它跑；启用后顺手把触发器关掉，保持
    用户「开机不自启」的原意（手动启动与触发器无关）。
    """
    if runtime_mode.is_user():
        st = guard_beat.read_status()
        if isinstance(st, dict) and st.get('pid'):
            return 0, '守护已在运行'
        cmd = [sys.executable]
        if not getattr(sys, 'frozen', False):
            script = os.path.abspath(sys.argv[0] or '')
            if not (os.path.isfile(script) and script.lower().endswith('.py')):
                script = os.path.join(panel_env.INSTALL_BASE, 'abg_main.py')
            cmd.append(script)
        cmd.extend(runtime_mode.USER_GUARD_ARGS)
        try:
            subprocess.Popen(cmd, cwd=panel_env.INSTALL_BASE,
                             creationflags=NOWIN, close_fds=True)
        except Exception as e:
            return 1, '启动普通模式守护失败：%r' % (e,)
        return 0, ''
    rc, out = ps_run("Start-ScheduledTask -TaskName '%s'" % TASK)
    if rc == 0:
        return rc, out
    # 0x80041326 = SCHED_E_TASK_DISABLED；不靠本地化文案判断（ps_run 里中文
    # 输出可能已经是替换字符，认不出来）。
    if '0x80041326' not in out and 'disabled' not in out.lower():
        return rc, out
    rc2, out2 = ps_run(
        "$t=Get-ScheduledTask -TaskName '%s'; "
        "Enable-ScheduledTask -TaskName '%s' | Out-Null; "
        "$t=Get-ScheduledTask -TaskName '%s'; "
        "$t.Triggers | ForEach-Object { $_.Enabled = $false }; "
        "Set-ScheduledTask -TaskName '%s' -Trigger $t.Triggers | Out-Null; "
        "Start-ScheduledTask -TaskName '%s'"
        % (TASK, TASK, TASK, TASK, TASK))
    if rc2 == 0:
        return 0, '任务原先被禁用，已启用后启动'
    return rc2, out2


def pick_family(root):
    try:
        fam = set(tkfont.families(root))
    except Exception:
        fam = set()
    for name in ('Microsoft YaHei UI', 'Microsoft YaHei', 'Segoe UI'):
        if name in fam:
            return name
    return 'TkDefaultFont'


def walk(widget):
    for child in widget.winfo_children():
        yield child
        for sub in walk(child):
            yield sub
