# -*- coding: utf-8 -*-
"""Windows 环境探测：DPI 感知、屏幕工作区、权限与可写判断、窗口图标、powershell。

全部是"向系统要一个事实"的薄封装，不含界面代码，所以面板之外的脚本（安装器
自检、诊断工具、截图脚本）也能直接复用。每个函数失败都只返回保守默认值、
不抛异常：探测失败不该拦住院子里的主流程。
"""
import ctypes
import os
import subprocess
import sys
import time
from ctypes import wintypes

import panel_env
import runtime_mode

BASE = panel_env.BASE
INSTALL_BASE = panel_env.INSTALL_BASE
CFG = panel_env.CFG
PS = panel_env.PS
TASKLIST = panel_env.TASKLIST
ICON_LIGHT = panel_env.ICON_LIGHT
ICON_DARK = panel_env.ICON_DARK
# 拉起子进程时不弹控制台窗口（CREATE_NO_WINDOW）。
NOWIN = 0x08000000
DPI_MODE = 'unknown'

# ---- DPI 感知 + 工作区 ----
def enable_dpi_awareness():
    """必须在创建 Tk 窗口之前调用。返回实际生效的模式。"""
    global DPI_MODE
    u = ctypes.windll.user32
    try:
        f = u.SetProcessDpiAwarenessContext
        f.argtypes = [ctypes.c_void_p]
        f.restype = wintypes.BOOL
        if f(ctypes.c_void_p((1 << 64) - 4)):       # PER_MONITOR_AWARE_V2 = -4
            DPI_MODE = 'PerMonitorV2'
            return DPI_MODE
    except Exception:
        pass
    try:
        f = ctypes.windll.shcore.SetProcessDpiAwareness
        f.argtypes = [ctypes.c_int]
        f.restype = ctypes.c_long
        if f(2) == 0:                                # PER_MONITOR_DPI_AWARE
            DPI_MODE = 'PerMonitor'
            return DPI_MODE
    except Exception:
        pass
    try:
        if u.SetProcessDPIAware():
            DPI_MODE = 'System'
            return DPI_MODE
    except Exception:
        pass
    # 到这里也可能是 exe manifest 已声明感知（此时调用会被系统拒绝，但 DPI 已正确）
    DPI_MODE = 'AlreadySetByManifest'
    return DPI_MODE


def system_dpi():
    u = ctypes.windll.user32
    try:
        f = u.GetDpiForSystem
        f.restype = wintypes.UINT
        d = int(f())
        if d >= 72:
            return d
    except Exception:
        pass
    try:
        h = u.GetDC(0)
        d = int(ctypes.windll.gdi32.GetDeviceCaps(h, 88))
        u.ReleaseDC(0, h)
        if d >= 72:
            return d
    except Exception:
        pass
    return 96


def window_dpi(hwnd):
    try:
        f = ctypes.windll.user32.GetDpiForWindow
        f.argtypes = [wintypes.HWND]
        f.restype = wintypes.UINT
        d = int(f(hwnd))
        if d >= 72:
            return d
    except Exception:
        pass
    return system_dpi()


class RECT(ctypes.Structure):
    _fields_ = [('left', wintypes.LONG), ('top', wintypes.LONG),
                ('right', wintypes.LONG), ('bottom', wintypes.LONG)]


class POINT(ctypes.Structure):
    _fields_ = [('x', wintypes.LONG), ('y', wintypes.LONG)]


def work_area():
    """屏幕工作区（排除任务栏），返回 left, top, width, height。"""
    try:
        r = RECT()
        if ctypes.windll.user32.SystemParametersInfoW(0x0030, 0, ctypes.byref(r), 0):
            return r.left, r.top, r.right - r.left, r.bottom - r.top
    except Exception:
        pass
    u = ctypes.windll.user32
    return 0, 0, int(u.GetSystemMetrics(0)), int(u.GetSystemMetrics(1))



# ---- 管理员 / 可写判断 / 提权重开 ----
def is_admin():
    """当前进程是否已提权。"""
    try:
        return bool(ctypes.windll.shell32.IsUserAnAdmin())
    except Exception:
        return False


def file_writable(path):
    """真开一次追加模式来判可写：os.access 在 UAC 虚拟化 / 继承 ACL 下会误报。"""
    try:
        with open(path, 'a', encoding='utf-8'):
            pass
        return True
    except Exception:
        return False


def dir_writable(path):
    """配置文件还不存在时，退而探测所在目录能否新建文件。"""
    probe = os.path.join(path, '.abg_write_probe.tmp')
    try:
        with open(probe, 'a', encoding='utf-8'):
            pass
        try:
            os.remove(probe)
        except OSError:
            pass
        return True
    except Exception:
        return False


def can_write_config():
    """面板能否把设置写进 config.json（决定是否给功能项置灰）。

    保存走的是"建 config.json.tmp → os.replace"，既需要**文件**可写，也需要
    **目录**可新建文件。只测文件追加写会在"文件被单独授权、目录仍受限"时误判
    为可写，用户改完开关保存失败且无提示（2026-11-11 审计发现）。
    """
    if not os.path.isdir(BASE):
        return False
    if os.path.exists(CFG) and not file_writable(CFG):
        return False
    return dir_writable(BASE)


def elevate_settings(args):
    """配置写不进去且当前不是管理员时自我提权重开面板。

    返回 True 表示已经把提权副本拉起来（本进程应立即退出）。返回 False 表示
    用户拒绝了 UAC（ShellExecuteW ≤ 32，含取消）或本次已是 --elevated 副本，
    调用方应以"置灰只读"模式正常打开面板。

    v2.19.0：普通用户模式**绝不**自动提权——用户明确要求普通模式，再弹 UAC
    就把模式意图推翻了。
    """
    if runtime_mode.is_user():
        return False
    if '--elevated' in args:
        return False            # 已经提权过一次仍然不可写：不再递归弹 UAC
    params = '--settings --elevated --mode=admin'
    if not getattr(sys, 'frozen', False):
        # 源码调试时 sys.executable 是 python.exe，只传开关会变成"python --settings"，
        # 提权副本启动即报错退出；必须把入口脚本一起带上。
        # python -c / -m 调试时 sys.argv[0] 是 '-c'/'pkg.mod'，不是可执行脚本路径，
        # 这种情况回退到本文件旁边的 abg_main.py（源码树里一定存在）。
        script = os.path.abspath(sys.argv[0] or '')
        if not (os.path.isfile(script) and script.lower().endswith('.py')):
            script = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                  'abg_main.py')
        params = '"%s" %s' % (script, params)
    try:
        sh = ctypes.windll.shell32
        sh.ShellExecuteW.argtypes = [wintypes.HWND, wintypes.LPCWSTR,
                                     wintypes.LPCWSTR, wintypes.LPCWSTR,
                                     wintypes.LPCWSTR, ctypes.c_int]
        sh.ShellExecuteW.restype = ctypes.c_ssize_t
        rc = sh.ShellExecuteW(None, 'runas', sys.executable, params, BASE, 1)
    except Exception:
        return False
    return bool(rc and rc > 32)


def open_user_settings():
    """以普通用户模式重新打开设置面板（不提权）。返回 (ok, 说明)。

    **高完整性级别进程不能调用本函数**：Popen 会继承当前高令牌，子进程会
    带着管理员令牌按 --mode=user 运行，标题却显示「非管理员模式」——这就是
    伪降级。降级到标准用户需要 shell/explorer 或 CreateProcessWithTokenW，
    两者都不能在所有环境下可靠保证，所以这里硬性拒绝，并引导用户走安装器
    创建的开始菜单「WBOX 设置（普通用户）」快捷方式。
    """
    if runtime_mode.token_admin():
        return False, ('当前进程是管理员权限，无法可靠降级为普通用户；'
                       '请从开始菜单打开「WBOX 设置（普通用户）」。')
    cmd = [sys.executable]
    if not getattr(sys, 'frozen', False):
        script = os.path.abspath(sys.argv[0] or '')
        if not (os.path.isfile(script) and script.lower().endswith('.py')):
            script = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                  'abg_main.py')
        cmd.append(script)
    cmd.extend(runtime_mode.USER_SETTINGS_ARGS)
    try:
        subprocess.Popen(cmd, cwd=INSTALL_BASE, creationflags=NOWIN,
                         close_fds=True)
    except Exception as e:
        return False, '%r' % (e,)
    return True, ''


# ---- 面板单实例 ----
_PANEL_MUTEX = None
PANEL_MUTEX_NAME = 'Local\\WBOXPanelSingleton'


def panel_single_instance(name=None):
    """命名互斥体：同一会话只留一个面板。返回 True 表示本进程应继续运行。

    守护有 Local\\WBOXSingleton，面板此前没有互斥：连开两次就留下两个面板
    进程，各自往通知区挂一枚 WBOX 图标（2026-11-20 实测「托盘多个 W」的成因）。
    重复启动时先通知已有面板弹出，再返回 False 让调用方退出。互斥体本身
    创建失败则放行——单实例是约束，不是功能前提。

    name 可覆盖：测试必须用独立名字，否则机器上正跑着面板时永远拿到
    ERROR_ALREADY_EXISTS，断言会被环境带偏，还会给真实面板发弹窗消息。
    """
    global _PANEL_MUTEX
    name = name or runtime_mode.panel_mutex_name()
    try:
        k = ctypes.WinDLL('kernel32', use_last_error=True)
        k.CreateMutexW.argtypes = [wintypes.LPVOID, wintypes.BOOL,
                                  wintypes.LPCWSTR]
        k.CreateMutexW.restype = wintypes.HANDLE
        h = k.CreateMutexW(None, False, name)
        err = ctypes.get_last_error()
        if h:
            _PANEL_MUTEX = h
        if err != 183:                    # ERROR_ALREADY_EXISTS
            return True
    except Exception:
        return True
    _notify_existing_panel()
    return False


def _notify_existing_panel():
    """让已有面板弹出：向其托盘消息窗模拟一次左键（走 CMD_OPEN 队列）。

    message-only 窗口收不到广播、FindWindowW 也找不到，必须用
    FindWindowExW(HWND_MESSAGE, ...) 枚举。托盘还没就绪时：
      - 用户模式：只认同一 exe、命令行含 --mode=user 的既有面板主窗口；
        绝不按 'WBOX' 标题兜底（两种模式主窗口同名，会跨模式唤醒），
        找不到就给出可读提示，绝不无声退出；
      - 管理员模式：保留旧的按标题显示兜底（与 v2.18 行为一致）。
    """
    try:
        import tray_icon
        u = ctypes.windll.user32
        u.FindWindowExW.argtypes = [wintypes.HWND, wintypes.HWND,
                                  wintypes.LPCWSTR, wintypes.LPCWSTR]
        u.FindWindowExW.restype = wintypes.HWND
        u.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT,
                                 wintypes.WPARAM, wintypes.LPARAM]
        # 只引用 wintypes 常量：单元测试会把 ctypes 换成只带 windll 的替身，
        # 这里若再读 ctypes.c_int 会在进入查找前就抛错并被兜底吞掉。
        u.ShowWindow.argtypes = [wintypes.HWND, wintypes.INT]
        u.SetForegroundWindow.argtypes = [wintypes.HWND]
        hwnd = 0
        # 托盘窗口是面板启动后才建的：重复启动恰好撞上创建过程时稍等片刻。
        for _ in range(3):
            hwnd = u.FindWindowExW(tray_icon.HWND_MESSAGE, None, None,
                                   runtime_mode.tray_window_title())
            if hwnd:
                break
            time.sleep(0.2)
        if hwnd:
            u.PostMessageW(hwnd, tray_icon.WM_TRAY, 1, tray_icon.WM_LBUTTONUP)
            return
        if runtime_mode.is_user():
            hwnd = _user_panel_hwnd()
            if hwnd:
                u.ShowWindow(hwnd, 9)            # SW_RESTORE
                u.SetForegroundWindow(hwnd)
                return
            _panel_unreachable_notice()
            return
        u.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
        u.FindWindowW.restype = wintypes.HWND
        hwnd = u.FindWindowW(None, 'WBOX')
        if hwnd:
            u.ShowWindow(hwnd, 5)         # SW_SHOW
            u.SetForegroundWindow(hwnd)
    except Exception:
        pass


def _process_image_path(pid):
    """按 pid 取映像路径（只读查询；失败返回空串）。"""
    try:
        k = ctypes.windll.kernel32
        k.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL,
                                  wintypes.DWORD]
        k.OpenProcess.restype = wintypes.HANDLE
        k.QueryFullProcessImageNameW.argtypes = [
            wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR,
            ctypes.POINTER(wintypes.DWORD)]
        k.QueryFullProcessImageNameW.restype = wintypes.BOOL
        k.CloseHandle.argtypes = [wintypes.HANDLE]
        k.CloseHandle.restype = wintypes.BOOL
        h = k.OpenProcess(0x1000, False, int(pid))   # QUERY_LIMITED_INFORMATION
        if not h:
            return ''
        try:
            size = wintypes.DWORD(32768)
            buf = ctypes.create_unicode_buffer(size.value)
            if k.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(size)):
                return buf.value
            return ''
        finally:
            k.CloseHandle(h)
    except Exception:
        return ''


def _process_cmdline(pid):
    """按 pid 取命令行（WMI/CIM 只读查询；失败返回空串）。"""
    try:
        rc, out = ps_run('(Get-CimInstance Win32_Process -Filter '
                         '"ProcessId=%d").CommandLine' % int(pid), timeout=5)
    except Exception:
        return ''
    if rc != 0:
        return ''
    lines = (out or '').strip().splitlines()
    return lines[0].strip() if lines else ''


def _cmdline_is_user_mode(cmd):
    argv = runtime_mode.split_windows_cmdline(cmd)
    low = [str(a).lower() for a in argv]
    mode = ''
    for i, arg in enumerate(low):
        if arg.startswith('--mode='):
            mode = arg.split('=', 1)[1]
        elif arg == '--mode' and i + 1 < len(low):
            mode = low[i + 1]
    return mode == 'user'


def _same_user_panel_process(pid):
    """该 pid 是否是本 exe 的普通模式面板（exe 路径 + --mode=user 双确认）。

    只认命令行，不看令牌/标题：管理员面板也由同一 exe 启动（可能同一用户
    SID），命令行里的 --mode 是唯一可靠区分；exe 路径相同则不会跨安装。
    """
    exe = _process_image_path(pid)
    if not exe:
        return False
    try:
        same = (os.path.normcase(os.path.abspath(exe))
                == os.path.normcase(os.path.abspath(sys.executable)))
    except Exception:
        same = False
    if not same:
        return False
    return _cmdline_is_user_mode(_process_cmdline(pid))


def _user_panel_hwnd():
    """找同一 exe、--mode=user 的既有面板主窗口（找不到返回 0）。"""
    try:
        u = ctypes.windll.user32
        proto = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND,
                                   wintypes.LPARAM)
        u.EnumWindows.argtypes = [proto, wintypes.LPARAM]
        u.EnumWindows.restype = wintypes.BOOL
        u.GetWindowThreadProcessId.argtypes = [wintypes.HWND,
                                               ctypes.POINTER(wintypes.DWORD)]
        u.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR,
                                    wintypes.INT]
        u.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR,
                                     wintypes.INT]
        found = []

        def _cb(hwnd, _lp):
            pid = wintypes.DWORD(0)
            u.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            if not pid.value:
                return True
            cls = ctypes.create_unicode_buffer(64)
            u.GetClassNameW(hwnd, cls, 64)
            if cls.value != 'TkTopLevel':
                return True
            title = ctypes.create_unicode_buffer(64)
            u.GetWindowTextW(hwnd, title, 64)
            if title.value != 'WBOX':        # 只认主窗口，不拉对话框
                return True
            if _same_user_panel_process(pid.value):
                found.append(hwnd)
                return False
            return True

        u.EnumWindows(proto(_cb), 0)
        return found[0] if found else 0
    except Exception:
        return 0


def _panel_unreachable_notice():
    """唤醒失败时的可读提示：重复启动的实例不能一声不响地消失。"""
    try:
        ctypes.windll.user32.MessageBoxW(
            None,
            'WBOX 设置已经在运行，但暂时没能切换到它的窗口。\n'
            '请稍后再试，或从通知区（系统托盘）的 WBOX 图标打开。',
            'WBOX', 0x40)                # MB_OK | MB_ICONINFORMATION
    except Exception:
        pass


# ---- ps_run ----
def ps_run(cmd, timeout=25):
    r = subprocess.run([PS, '-NoProfile', '-NonInteractive', '-Command', cmd],
                       creationflags=NOWIN, stdout=subprocess.PIPE,
                       stderr=subprocess.PIPE, timeout=timeout)
    return r.returncode, (r.stdout + r.stderr).decode('utf-8', 'replace').strip()



# ---- 窗口图标（任务栏 / 任务管理器） ----
# ---------------- 窗口图标（任务管理器 / 任务栏 / Alt+Tab） ----------------
# Tk 的 wm iconbitmap 只保证大图标；任务管理器「进程」列表、任务栏预览
# 与 Alt+Tab 取的是窗口 ICON_SMALL，不显式设置会回退成 Tk 默认羽毛图标。
WM_SETICON = 0x0080
WM_GETICON = 0x007F
ICON_SMALL, ICON_BIG = 0, 1
IMAGE_ICON = 1
LR_LOADFROMFILE = 0x0010
_HICONS = {}


def _user32_calls():
    u = ctypes.windll.user32
    load = u.LoadImageW
    load.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p, ctypes.c_uint,
                     ctypes.c_int, ctypes.c_int, ctypes.c_uint]
    load.restype = ctypes.c_void_p
    send = u.SendMessageW
    send.argtypes = [ctypes.c_void_p, ctypes.c_uint,
                     ctypes.c_size_t, ctypes.c_ssize_t]
    send.restype = ctypes.c_ssize_t
    return send, load


def win_hwnd(win):
    """取顶层 frame 的 HWND：任务栏与任务管理器读它，而不是客户区子窗口。"""
    try:
        frame = win.wm_frame()
        if frame:
            return int(frame, 16)
    except Exception:
        pass
    return int(win.winfo_id())


def set_window_icons(win, path):
    """同时设置 ICON_SMALL / ICON_BIG 为设计图标，返回 (small_ok, big_ok)。"""
    if not os.path.isfile(path):
        return False, False
    try:
        send, load = _user32_calls()
        u = ctypes.windll.user32
        hwnd = win_hwnd(win)
        small_size = u.GetSystemMetrics(49) or 16      # SM_CXSMICON
        big_size = u.GetSystemMetrics(11) or 32        # SM_CXICON
        ok = []
        for which, size in ((ICON_SMALL, small_size), (ICON_BIG, big_size)):
            key = (path, size)
            h = _HICONS.get(key)
            if not h:
                h = load(None, path, IMAGE_ICON, size, size, LR_LOADFROMFILE)
                if h:
                    _HICONS[key] = h
            if h:
                send(hwnd, WM_SETICON, which, h)
                ok.append(which)
        return ICON_SMALL in ok, ICON_BIG in ok
    except Exception:
        return False, False


def get_window_icons(win):
    """自检用：读回窗口当前的大小图标句柄是否都已设置。"""
    try:
        send, _ = _user32_calls()
        hwnd = win_hwnd(win)
        return (bool(send(hwnd, WM_GETICON, ICON_SMALL, 0)),
                bool(send(hwnd, WM_GETICON, ICON_BIG, 0)))
    except Exception:
        return False, False
