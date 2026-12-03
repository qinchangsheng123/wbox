# -*- coding: utf-8 -*-
"""WBOX - 运行模式（v2.19.0）：管理员模式 / 普通用户模式。

为什么要有这个模块：
  v2.18 及以前只有一个隐含的「管理员」运行方式：配置、日志、pid、心跳管道、
  mutex 全在安装目录 / Local\\ 命名空间，守护由计划任务以 Highest 启动。
  标准用户既读不到管理员进程的状态（MIC 的 NO_WRITE_UP 让 Local\\ 对象对
  中完整性进程直接 ACCESS_DENIED），也不该被要求为「看一眼设置」而提权。

  本模块只做三件事，不 import 任何 Win32 / tkinter：
    1. 解析 `--mode=admin|user`（缺省 admin），非法值返回错误而不是猜；
    2. 给出模式相关的路径 / 命名对象（mutex、管道）与权限口径；
    3. 用户模式的「管理员专属能力」集中开关与配置保护值（overlay）。

事实分级：
  - 「令牌是否提权」以 win_env.is_admin() 为准，**不看 --mode**；
  - 「当前运行模式」看 --mode；两者可以不一致（管理员用普通模式打开、
    标准用户用缺省管理员模式打开），不一致时由面板给出人话说明，绝不
    通过伪造 is_admin 或降低保护名单让界面"看起来能用"。
"""
import copy
import ctypes
import os
import sys

MODE_ADMIN = 'admin'
MODE_USER = 'user'
MODES = (MODE_ADMIN, MODE_USER)

# 普通用户模式下的启动参数：安装器创建的快捷方式 / 面板「以普通用户模式重开」
USER_SETTINGS_ARGS = ('--settings', '--mode=user')
USER_GUARD_ARGS = ('--guard', '--mode=user')

_MODE = None
_PARSE_ERROR = ''
_SID = None

# 需要管理员令牌的能力（键只用于面板/日志文案，不是安全边界：
# 真正的边界是不启用 SeDebug、不加载 requires_admin 插件、只跑当前用户进程）。
FEATURES = {
    'ace_control': 'ACE 清理 / 限速',
    'process_force_close': '强制结束高权限进程',
    'afterburner_control': '小飞机联动 / 提权启动',
    'rtss_manage': '接管 RTSS',
    'popup_kill': '结束弹窗宿主进程树',
    'plugin_manage': '安装 / 更新 / 卸载插件',
    'program_uninstall': '卸载 WBOX',
    'scheduled_task': '计划任务 / 开机自启管理',
}

# 配置路径 -> 能力。面板据此置灰单项；守护侧用 overlay 强制安全值。
PATH_FEATURE = {
    'ace_cleanup.enabled': 'ace_control',
    'ace_cleanup.dry_run': 'ace_control',
    'ace_throttle.enabled': 'ace_control',
    'ace_throttle.delay_sec': 'ace_control',
    'ace_throttle.io_priority': 'ace_control',
    'ace_throttle.affinity_last_core': 'ace_control',
    'afterburner_enabled': 'afterburner_control',
    'force_close': 'process_force_close',
    'manage_rtss': 'rtss_manage',
    'popup_guard.kill_tree': 'popup_kill',
}


class ModeError(ValueError):
    """--mode 取值非法。入口负责把它变成明确的错误提示，不静默回退。"""


def _normalize(value):
    v = str(value or '').strip().lower()
    if v in MODES:
        return v
    raise ModeError('未知运行模式 %r：只接受 admin（管理员）或 user（普通用户）'
                    % (value,))


def parse_argv(argv):
    """从命令行解析模式，返回 (mode, error)。不修改全局状态。

    支持 `--mode=user` 与 `--mode user`。没写返回 (admin, '')。
    """
    mode = MODE_ADMIN
    i = 0
    while i < len(argv):
        a = str(argv[i])
        low = a.lower()
        if low.startswith('--mode='):
            raw = a.split('=', 1)[1]
        elif low == '--mode':
            if i + 1 >= len(argv):
                return MODE_ADMIN, '--mode 后面缺少取值（admin 或 user）'
            raw = argv[i + 1]
            i += 1
        else:
            i += 1
            continue
        try:
            mode = _normalize(raw)
        except ModeError as e:
            return MODE_ADMIN, str(e)
        i += 1
    return mode, ''


def set_mode(mode):
    """设定本次进程的运行模式。入口必须先调它，再 import panel_env。"""
    global _MODE, _PARSE_ERROR
    _MODE = _normalize(mode)
    _PARSE_ERROR = ''
    return _MODE


def set_from_argv(argv=None):
    """按命令行设定模式；返回错误文本（空串=成功）。"""
    global _MODE, _PARSE_ERROR
    mode, err = parse_argv(sys.argv[1:] if argv is None else list(argv))
    if err:
        _PARSE_ERROR = err
        _MODE = MODE_ADMIN        # 失败时不启动业务逻辑，入口负责报错退出
        return err
    _MODE = mode
    _PARSE_ERROR = ''
    return ''


def get_mode():
    """当前模式。被直接 import（如单跑面板源码）时按 argv 惰性解析。"""
    global _MODE
    if _MODE is None:
        mode, err = parse_argv(sys.argv[1:])
        _MODE = mode
        if err:
            global _PARSE_ERROR
            _PARSE_ERROR = err
    return _MODE


def parse_error():
    return _PARSE_ERROR


def is_user(mode=None):
    return (mode or get_mode()) == MODE_USER


def is_admin_mode(mode=None):
    return (mode or get_mode()) == MODE_ADMIN


def reset_for_tests():
    """测试专用：清空缓存的模式与 SID，不碰任何系统状态。"""
    global _MODE, _PARSE_ERROR, _SID
    _MODE = None
    _PARSE_ERROR = ''
    _SID = None


def split_windows_cmdline(text):
    """按 Windows 规则拆命令行（保留带引号路径里的空格）。

    注册表 Run 值、进程命令行都由系统按 CommandLineToArgvW 解释；自己
    split(' ') 会把 "C:\\Program Files\\..." 拆坏，进而把正常项误判成陈旧。
    取不到系统 API 时退回空白拆分——调用方只用它做归属判断/展示，
    绝不据此执行任何命令。放这里是为了让面板与卸载器共用同一份语义。
    """
    text = str(text or '')
    if not text.strip():
        return []
    try:
        shell32 = ctypes.windll.shell32
        shell32.CommandLineToArgvW.argtypes = [
            ctypes.c_wchar_p, ctypes.POINTER(ctypes.c_int)]
        shell32.CommandLineToArgvW.restype = ctypes.POINTER(ctypes.c_wchar_p)
        kernel32 = ctypes.windll.kernel32
        kernel32.LocalFree.argtypes = [ctypes.c_void_p]
        kernel32.LocalFree.restype = ctypes.c_void_p
        argc = ctypes.c_int(0)
        argv = shell32.CommandLineToArgvW(text, ctypes.byref(argc))
        if not argv:
            return text.split()
        try:
            return [argv[i] for i in range(argc.value)]
        finally:
            kernel32.LocalFree(ctypes.cast(argv, ctypes.c_void_p))
    except Exception:
        return text.split()


# ---------------------------------------------------------------- 权限口径

def token_admin():
    """当前进程令牌是否提权。延迟 import win_env 以避免循环依赖。"""
    try:
        import win_env
        return bool(win_env.is_admin())
    except Exception:
        return False


def privileged(token_admin_value=None):
    """是否能执行管理员专属能力：**意图=admin 且令牌=管理员**，两者缺一不可。

    普通用户模式下即使令牌是管理员也不启用（数据/对象按用户隔离，
    避免给用户一个「名义上是普通模式、实际却在动系统」的混合体）。
    """
    if is_user():
        return False
    if token_admin_value is None:
        token_admin_value = token_admin()
    return bool(token_admin_value)


def feature_allowed(feature, token_admin_value=None):
    if feature not in FEATURES:
        return True
    return privileged(token_admin_value)


def path_feature(path):
    return PATH_FEATURE.get(str(path or ''))


def setting_allowed(path, token_admin_value=None):
    """单项设置是否可写。返回 (bool, 原因)。"""
    feat = path_feature(path)
    if feat is None:
        return True, ''
    if feature_allowed(feat, token_admin_value):
        return True, ''
    if is_user():
        return False, '普通用户模式不启用（需管理员模式）'
    return False, '需要管理员权限'


# ---------------------------------------------------------------- 状态文案

def status_text(token_admin_value=None):
    """面板常驻展示的**真实权限**：只看令牌，不看 --mode。"""
    if token_admin_value is None:
        token_admin_value = token_admin()
    return '管理员模式' if token_admin_value else '非管理员模式'


def intent_text(mode=None):
    """按启动参数表达的模式，仅用于解释数据/对象隔离口径。"""
    return '普通用户模式' if is_user(mode) else '管理员模式'


def mode_notice(mode=None, token_admin_value=None):
    """意图与真实权限不一致 / 普通模式时的人话说明；空串表示无需额外提示。"""
    if token_admin_value is None:
        token_admin_value = token_admin()
    if is_user(mode):
        if token_admin_value:
            return ('当前以普通用户模式运行：数据保存在当前用户目录；'
                    'ACE 清理、接管 RTSS、强制结束进程等管理员功能不会启用。')
        return ('当前以普通用户模式运行：不需要管理员权限，'
                '数据保存在当前用户目录；管理员专属功能已禁用。')
    if not token_admin_value:
        return ('当前以非管理员权限运行（启动方式为管理员模式，但令牌未提权）：'
                'ACE 清理/限速、接管 RTSS、强制结束进程、插件安装与卸载等'
                '需要管理员权限，已禁用。')
    return ''


# ---------------------------------------------------------------- 路径 / 命名对象

def _sid_text():
    """当前用户 SID（字符串）。取不到时用稳定的环境名兜底，绝不抛异常。"""
    global _SID
    if _SID:
        return _SID
    try:
        adv = ctypes.windll.advapi32
        k32 = ctypes.windll.kernel32
        TOKEN_QUERY = 0x0008
        TokenUser = 1

        class SID_AND_ATTRIBUTES(ctypes.Structure):
            _fields_ = [('Sid', ctypes.c_void_p),
                        ('Attributes', ctypes.c_ulong)]

        class TOKEN_USER(ctypes.Structure):
            _fields_ = [('User', SID_AND_ATTRIBUTES)]

        k32.GetCurrentProcess.restype = ctypes.c_void_p
        k32.CloseHandle.argtypes = [ctypes.c_void_p]
        k32.CloseHandle.restype = ctypes.c_int
        adv.OpenProcessToken.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                         ctypes.POINTER(ctypes.c_void_p)]
        adv.OpenProcessToken.restype = ctypes.c_int
        adv.GetTokenInformation.argtypes = [ctypes.c_void_p, ctypes.c_int,
                                            ctypes.c_void_p, ctypes.c_ulong,
                                            ctypes.POINTER(ctypes.c_ulong)]
        adv.GetTokenInformation.restype = ctypes.c_int
        adv.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p,
                                               ctypes.POINTER(ctypes.c_wchar_p)]
        adv.ConvertSidToStringSidW.restype = ctypes.c_int
        k32.LocalFree.argtypes = [ctypes.c_void_p]

        tok = ctypes.c_void_p()
        if adv.OpenProcessToken(k32.GetCurrentProcess(), TOKEN_QUERY,
                                ctypes.byref(tok)):
            try:
                need = ctypes.c_ulong(0)
                adv.GetTokenInformation(tok, TokenUser, None, 0,
                                        ctypes.byref(need))
                buf = ctypes.create_string_buffer(max(64, int(need.value)))
                if adv.GetTokenInformation(tok, TokenUser, buf, len(buf),
                                           ctypes.byref(need)):
                    tu = ctypes.cast(buf, ctypes.POINTER(TOKEN_USER)).contents
                    sid_str = ctypes.c_wchar_p()
                    if adv.ConvertSidToStringSidW(
                            tu.User.Sid, ctypes.byref(sid_str)) and sid_str.value:
                        _SID = sid_str.value
                        k32.LocalFree(sid_str)
            finally:
                k32.CloseHandle(tok)
    except Exception:
        _SID = ''
    if not _SID:
        # 兜底：同机同名用户不同 SID 的极端情况下可能重名，但对象名只用于
        # 同一会话内的隔离；取不到 SID 时不能因此把两种模式混到一起。
        name = os.environ.get('USERNAME') or os.environ.get('USER') or 'user'
        _SID = 'name-' + ''.join(ch if ch.isalnum() else '_' for ch in name)[:32]
    return _SID


def object_suffix(mode=None):
    """命名对象后缀：管理员模式为空（与旧版完全兼容），用户模式带 SID。"""
    if not is_user(mode):
        return ''
    return '_u_' + _sid_text()


def guard_mutex_name(mode=None):
    return 'Local\\WBOXSingleton' + object_suffix(mode)


def panel_mutex_name(mode=None):
    return 'Local\\WBOXPanelSingleton' + object_suffix(mode)


def pipe_name(mode=None):
    return r'\\.\pipe\WBOXGuardBeat' + object_suffix(mode)


def other_pipe_name(mode=None):
    """另一运行模式的心跳管道名，仅用于「检测到另一模式在跑」的提示。"""
    other = MODE_ADMIN if is_user(mode) else MODE_USER
    return pipe_name(other)


def tray_window_title(mode=None):
    """托盘消息窗标题：管理员模式保持旧名，用户模式带 SID 后缀。

    面板重复启动时靠 FindWindowExW(HWND_MESSAGE, 标题) 找已有托盘并唤醒它；
    两种模式共用一个标题就会把用户模式的窗口唤醒成管理员面板（或反过来）。
    """
    if not is_user(mode):
        return 'WBOX Tray'
    return 'WBOX Tray' + object_suffix(mode)


def user_data_root():
    """普通用户模式的数据目录：%LOCALAPPDATA%\\WBOX，可用 WBOX_USER_DIR 覆盖。"""
    override = os.environ.get('WBOX_USER_DIR')
    if override:
        return os.path.abspath(override)
    root = os.environ.get('LOCALAPPDATA')
    if not root:
        root = os.path.join(os.path.expanduser('~'), 'AppData', 'Local')
    return os.path.join(root, 'WBOX')


# ---------------------------------------------------------------- 配置保护值

def apply_user_overlay(cfg):
    """返回 (新配置, 变更说明列表)。

    普通用户模式下，管理员专属动作不再执行；这里把对应的配置项强制成安全值，
    同时保持「只改值不删键」：插件即便从旧配置里读到 True 也会看到 False。
    面板仍会按 PATH_FEATURE 把这些行置灰并写明原因，界面与守护口径一致。
    """
    out = copy.deepcopy(cfg) if isinstance(cfg, dict) else {}
    notes = []
    if not is_user():
        return out, notes

    def set_path(path, value, label):
        head = path.split('.', 1)[0]
        if head not in out:
            return
        cur = out
        parts = path.split('.')
        for p in parts[:-1]:
            nxt = cur.get(p)
            if not isinstance(nxt, dict):
                return
            cur = nxt
        old = cur.get(parts[-1], None)
        cur[parts[-1]] = value
        if old != value:
            notes.append(label)

    set_path('ace_cleanup.enabled', False, 'ACE 清理')
    set_path('ace_throttle.enabled', False, 'ACE 限速')
    # 小飞机：普通模式下不启动、不接管，连"优雅关闭"也不做。
    # 启动路径在目录 ACL 不允许时会走 ShellExecute(runas) —— 普通模式绝不能
    # 因为一个插件联动偷偷弹 UAC。设置页对应行同时按 PATH_FEATURE 置灰。
    set_path('afterburner_enabled', False, '小飞机联动')
    set_path('force_close', False, '强制结束小飞机')
    set_path('manage_rtss', False, '接管 RTSS')
    set_path('popup_guard.kill_tree', False, '结束弹窗进程树')
    return out, notes
