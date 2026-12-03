# -*- coding: utf-8 -*-
"""v2.19.0 双模式面板：状态文案 / 用户目录 / requires_admin 跳过 / 权限不足不伪装。

覆盖四条用户能看到的行为（全部离线，不启停真实守护、不写生产注册表）：

  1. 标题栏与设置页「当前权限」只按令牌显示「管理员模式 / 非管理员模式」，
     两种 is_admin 情形都有断言；
  2. 普通模式从用户目录读插件，requires_admin 插件露一行「需管理员，已跳过」，
     不是加载失败；
  3. 心跳读不到时区分「没运行」与「权限不足」，ACCESS_DENIED 绝不显示成
     「守护没在运行」；
  4. 日志写失败在设置页显示「写入失败」；自检输出数据目录不可写时退到桌面，
     不抛异常。

用法：C:\\Python38\\python.exe test\\test_mode_panel.py
"""
import json
import os
import shutil
import sys
import tempfile
import types
import ctypes

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SRC = os.path.join(ROOT, 'src')
sys.path.insert(0, SRC)

TMP_INST = tempfile.mkdtemp(prefix='wbox_panel_inst_')
TMP_USER = tempfile.mkdtemp(prefix='wbox_panel_user_')
# 插件代码 = 安装目录只读资源；普通模式配置/插件状态在用户目录。
PLUGINS = os.path.join(TMP_INST, 'plugins')
os.makedirs(PLUGINS)
for _name in ('icon-light.ico', 'icon-dark.ico'):
    _src = os.path.join(ROOT, 'app', _name)
    if os.path.isfile(_src):
        shutil.copy(_src, os.path.join(TMP_INST, _name))
with open(os.path.join(TMP_USER, 'config.json'), 'w', encoding='utf-8') as _f:
    json.dump({'ui_skin': 'plain', 'ui_appearance': 'light',
               'ui_size': 'small', 'afterburner_enabled': True}, _f)


def make_plugin(pid, name, order, requires_admin=False, toggle=None):
    d = os.path.join(PLUGINS, pid)
    os.makedirs(d)
    manifest = {'id': pid, 'name': name, 'version': '1.2.3', 'api': 1,
                'icon': 'dot', 'order': order, 'home': True,
                'toggle': toggle or [pid + '_enabled'],
                'entry': 'plugin.py:Plugin',
                'publisher': 'WBOX', 'tip': name}
    if requires_admin:
        manifest['requires_admin'] = True
    with open(os.path.join(d, 'plugin.json'), 'w', encoding='utf-8') as f:
        json.dump(manifest, f, ensure_ascii=False)
    with open(os.path.join(d, 'plugin.py'), 'w', encoding='utf-8') as f:
        f.write('import plugin_api\n\n\n'
                'class Plugin(plugin_api.WBOXPlugin):\n'
                "    DEFAULT_CONFIG = {'%s_enabled': False}\n" % pid)


make_plugin('safe', '普通插件', 10)
make_plugin('adm', '管理员插件', 20, requires_admin=True)
# 普通插件但开关落在管理员专属键上（小飞机联动的真实形态）：开关必须在
# 普通模式下置灰并显示运行期实际值 False，不能"显示开着、守护却不执行"。
make_plugin('ab', '小飞机联动', 30, toggle=['afterburner_enabled'])

# 面板必须在 import 时就读到普通模式：先定 argv，再 import。
os.environ['ABG_BASE'] = TMP_INST
os.environ['WBOX_USER_DIR'] = TMP_USER
_argv = sys.argv
sys.argv = ['abg_main.py', '--settings', '--mode=user']
for _m in ('settings_gui', 'panel_env', 'win_env', 'panel_state',
           'ui_gfx', 'ui_widgets'):
    sys.modules.pop(_m, None)
import runtime_mode  # noqa: E402
runtime_mode.reset_for_tests()
import tkinter as tk  # noqa: E402
import guard_beat  # noqa: E402
import panel_state as ps  # noqa: E402
import win_env  # noqa: E402
import settings_gui as sg  # noqa: E402

# build_user_app() 会把两处 is_admin 改写成 False（构造普通模式面板的前提）。
# 它们是模块级全局，泄漏到后面的用例会让 open_user_settings 等行为变样，
# 这里保存真实实现，测试结束原样放回。
_REAL_SG_IS_ADMIN = sg.is_admin
_REAL_WIN_IS_ADMIN = win_env.is_admin

PASSED, FAILED = [], []


def check(cond, msg):
    (PASSED if cond else FAILED).append(msg)
    print(('  ok   ' if cond else '  FAIL ') + msg)


def labels(body):
    return [w.cget('text') for w in sg.walk(body)
            if isinstance(w, tk.Label)]


def test_heartbeat_reason():
    print('[1] 心跳原因：权限不足 / 没运行 / 其他错误分得清')
    gb = guard_beat
    real = gb._kernel

    class FakeKernel(object):
        def __init__(self, err):
            self.err = err

        def CreateFileW(self, *a):
            return gb.INVALID_HANDLE_VALUE

        def GetLastError(self):
            return self.err

        def CloseHandle(self, *a):
            return True

    try:
        gb._kernel = lambda: FakeKernel(gb.ERROR_ACCESS_DENIED)
        _st, reason = gb.read_status_detail(
            r'\\.\pipe\wbox_mode_probe_none', deadline_ms=60)
        check(reason == 'access_denied',
              'ACCESS_DENIED => reason=access_denied（%r）' % reason)
        check('权限不足' in gb.reason_text(reason),
              '面板文案是「权限不足」而不是「没在运行」：%s'
              % gb.reason_text(reason))

        gb._kernel = lambda: FakeKernel(gb.ERROR_FILE_NOT_FOUND)
        _st, reason = gb.read_status_detail(
            r'\\.\pipe\wbox_mode_probe_none', deadline_ms=60)
        check(reason == 'not_running',
              '管道不存在 => reason=not_running（%r）' % reason)
        check('没在运行' in gb.reason_text(reason),
              '确实没起才说「守护没在运行」：%s' % gb.reason_text(reason))

        gb._kernel = lambda: FakeKernel(87)
        _st, reason = gb.read_status_detail(
            r'\\.\pipe\wbox_mode_probe_none', deadline_ms=60)
        check(reason == 'error_87', '其他错误保留错误码（%r）' % reason)
    finally:
        gb._kernel = real

    # guard_snapshot：ACCESS_DENIED 时状态行不是「没运行」
    real_detail = ps.guard_beat.read_status_detail
    real_other = ps.other_mode_guard
    try:
        ps.guard_beat.read_status_detail = lambda *a, **k: (None,
                                                            'access_denied')
        ps.other_mode_guard = lambda: None
        snap = ps.guard_snapshot()
        check(snap['running'] is False, '权限不足不能当成运行中')
        check(snap['reason'] == 'access_denied', '快照保留原因代码')
        check('权限不足' in snap['state'] and '没在运行' not in snap['state'],
              '状态行写明权限不足（%r）' % snap['state'])
    finally:
        ps.guard_beat.read_status_detail = real_detail
        ps.other_mode_guard = real_other

    print('[2] 用户模式的启停 / 自启绝不碰机器计划任务')
    real_popen = ps.subprocess.Popen
    real_ps_run = ps.ps_run
    real_read = ps.guard_beat.read_status
    popen_calls = []

    def fake_popen(cmd, **kw):
        popen_calls.append((list(cmd), dict(kw)))
        return types.SimpleNamespace(pid=4242)

    def boom(*a, **k):
        raise AssertionError('普通模式调用了计划任务 ps_run：%r' % (a,))

    try:
        runtime_mode.set_mode('user')
        ps.subprocess = types.SimpleNamespace(
            Popen=fake_popen, list2cmdline=real_popen.__module__ and
            __import__('subprocess').list2cmdline)
        ps.guard_beat.read_status = lambda *a, **k: None
        ps.ps_run = boom
        rc, out = ps.start_guard()
        check(rc == 0 and len(popen_calls) == 1,
              '普通模式直接起当前用户守护（rc=%r, popen=%d）'
              % (rc, len(popen_calls)))
        cmd = popen_calls[0][0] if popen_calls else []
        check(cmd[-2:] == ['--guard', '--mode=user'],
              '启动参数带 --guard --mode=user（%r）' % (cmd[-2:],))
        check(popen_calls and
              os.path.normcase(popen_calls[0][1].get('cwd', ''))
              == os.path.normcase(TMP_INST),
              '工作目录是安装目录（源码入口 abg_main.py 所在）')
        check(ps._user_autostart_cmd().rstrip('"').endswith(
            '--guard --mode=user'),
              'HKCU Run 命令同样是普通模式守护')

        class FakeKey(object):
            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

        class FakeWinreg(object):
            HKEY_CURRENT_USER = 'HKCU'
            KEY_SET_VALUE = 2
            REG_SZ = 1

            def __init__(self):
                self.values = {}
                self.opened = []

            def OpenKey(self, *a):
                self.opened.append(a)
                return FakeKey()

            def SetValueEx(self, _key, name, _res, _typ, value):
                self.values[name] = value

            def DeleteValue(self, _key, name):
                if name not in self.values:
                    raise FileNotFoundError(name)
                del self.values[name]

            def QueryValueEx(self, _key, name):
                if name not in self.values:
                    raise FileNotFoundError(name)
                return self.values[name], 1

        fw = FakeWinreg()
        real_winreg = ps.winreg
        try:
            ps.winreg = fw
            rc, _out = ps.set_autostart(True)
            check(rc == 0 and 'WBOX' in fw.values,
                  '普通模式开机自启写 HKCU Run（rc=%r）' % rc)
            check(fw.values.get('WBOX', '').find('--mode=user') >= 0,
                  '自启命令是普通模式：%s' % fw.values.get('WBOX'))
            on, why = ps.autostart_detail()
            check(on is True and why == '', '普通模式自启状态读 HKCU Run')
            orig_query = fw.QueryValueEx
            fw.QueryValueEx = lambda _k, _n: (_ for _ in ()).throw(
                PermissionError('denied'))
            on, why = ps.autostart_detail()
            check(on is False and '无法读取' in why and 'denied' in why,
                  '读不到时给原因，不静默显示「未开启」：%r' % (why,))
            fw.QueryValueEx = orig_query

            # L4：非空但陈旧/指错程序的 Run 值不能算「已开启」。
            fw.values['WBOX'] = ('"C:\\Stale\\WBOX.exe" --guard '
                                 '--mode=user')
            on, why = ps.autostart_detail()
            check(on is False and '不是当前程序' in why,
                  '陈旧路径视为未开启并说明原因：%r' % (why,))
            fw.values['WBOX'] = ps._user_autostart_cmd().replace(
                '--mode=user', '--mode=admin')
            on, why = ps.autostart_detail()
            check(on is False and '--mode=user' in why,
                  '缺少 --mode=user 视为未开启：%r' % (why,))
            fw.values['WBOX'] = ps._user_autostart_cmd().replace(
                '--guard', '--settings')
            on, why = ps.autostart_detail()
            check(on is False and '--guard' in why,
                  '缺少 --guard 视为未开启：%r' % (why,))
            fw.values['WBOX'] = ps._user_autostart_cmd()
            on, why = ps.autostart_detail()
            check(on is True and why == '',
                  '当前程序 + --guard --mode=user 才算开启')
        finally:
            ps.winreg = real_winreg
    finally:
        ps.subprocess = __import__('subprocess')
        ps.ps_run = real_ps_run
        ps.guard_beat.read_status = real_read

    # 管理员模式仍然走计划任务（无回归）
    admin_calls = []
    real_ps_run2 = ps.ps_run
    try:
        runtime_mode.set_mode('admin')
        ps.ps_run = lambda cmd, timeout=25: (
            admin_calls.append(cmd) or (0, ''))
        rc, _out = ps.set_autostart(True)
        check(rc == 0 and any('Set-ScheduledTask' in c for c in admin_calls),
              '管理员模式关自启仍切计划任务触发器')
        admin_calls[:] = []
        rc, _out = ps.start_guard()
        check(rc == 0 and any('Start-ScheduledTask' in c for c in admin_calls),
              '管理员模式启动仍走 Start-ScheduledTask')
    finally:
        ps.ps_run = real_ps_run2


def test_diagnostics_needs_admin():
    print('[7] L1 插件健康：needs_admin 不算「未加载」')
    st = {'pid': 1, 'events': {'mode': 'event'},
          'plugins': [{'id': 'adm', 'status': 'needs_admin'},
                      {'id': 'safe', 'status': 'ok'}]}
    ev, pl, note = ps.guard_diagnostics(st=st)
    check(ev == '事件驱动' and note == '', '健康快照正常解析')
    check('未加载' not in pl and pl == '全部正常',
          'needs_admin 不报未加载（%r）' % (pl,))
    st['plugins'].append({'id': 'bad', 'status': 'load_failed'})
    _ev, pl2, _note = ps.guard_diagnostics(st=st)
    check(pl2 == '1 个未加载', '真正的加载失败仍然计数（%r）' % (pl2,))


def test_uninstall_branches():
    print('[8] M1 卸载参数分支：用户态拒绝且 /S 静默；管理员意图交给 ensure_admin')
    import abg_main
    import uninstall_core

    real_fatal = abg_main._fatal
    real_uninstall = uninstall_core.main
    real_argv = sys.argv
    real_admin = win_env.is_admin          # [8] 会改写，必须还原
    fatals, calls = [], []
    try:
        abg_main._fatal = lambda text: fatals.append(text)
        uninstall_core.main = lambda argv=None: (calls.append(argv) or 0)

        runtime_mode.set_mode('user')
        sys.argv = ['abg_main.py', '--mode=user', '/uninstall']
        rc = abg_main.main()
        check(rc == 1 and not calls and len(fatals) == 1,
              '普通用户模式拒绝卸载并弹一次说明（rc=%r）' % rc)
        check(fatals and '已安装的应用' in fatals[0]
              and 'WBOX.exe /uninstall' in fatals[0],
              '提示给出「设置 → 应用」与管理员 /uninstall 两条可行路径')

        fatals[:] = []
        calls[:] = []
        sys.argv = ['abg_main.py', '--mode=user', '/S', '/uninstall']
        rc = abg_main.main()
        check(rc == 1 and not calls and not fatals,
              '普通用户模式 /S 卸载：拒绝但不弹模态框')

        fatals[:] = []
        calls[:] = []
        runtime_mode.set_mode('admin')
        sys.argv = ['abg_main.py', '/uninstall']
        win_env.is_admin = lambda: False
        rc = abg_main.main()
        check(rc == 0 and calls == [None] and not fatals,
              '管理员意图未提权仍交给 uninstall_core（由 ensure_admin 自我提权）')
    finally:
        abg_main._fatal = real_fatal
        uninstall_core.main = real_uninstall
        sys.argv = real_argv
        win_env.is_admin = real_admin
        runtime_mode.set_mode('admin')


class _FakeRegKey(object):
    def __init__(self, owner, sid):
        self.owner = owner
        self.sid = sid

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False


class FakeHkuWinreg(object):
    """最小 winreg 替身：只覆盖 HKU 枚举与 Run 值读取/删除。"""

    HKEY_USERS = 'HKU'
    KEY_QUERY_VALUE = 1
    KEY_SET_VALUE = 2

    def __init__(self, values, denied=(), sids=None):
        # sid -> {value_name: (data, type)}
        self.values = values
        self.denied = set(denied)
        self.sids = list(sids) if sids is not None else sorted(values)
        self.deleted = []

    def EnumKey(self, root, i):
        if i < len(self.sids):
            return self.sids[i]
        raise OSError(259, 'No more data')

    def OpenKey(self, root, path, res=0, access=0):
        sid = path.split('\\', 1)[0]
        if sid in self.denied:
            raise PermissionError(5, 'Access is denied')
        if sid not in self.values:
            raise FileNotFoundError(2, 'not found')
        return _FakeRegKey(self, sid)

    def QueryValueEx(self, key, name):
        vals = self.values.get(key.sid, {})
        if name not in vals:
            raise FileNotFoundError(2, 'not found')
        return vals[name]

    def DeleteValue(self, key, name):
        self.values.get(key.sid, {}).pop(name, None)
        self.deleted.append((key.sid, name))


def test_uninstall_autostart():
    print('[9] L3 卸载清理各用户 HKU Run\\WBOX（/S 无模态框）')
    import uninstall_core

    class FakeUser32(object):
        def __init__(self):
            self.messages = []

        def MessageBoxW(self, *a):
            self.messages.append(a)
            return 6

    exe = r'C:\Probe\WBOX.exe'
    fw = FakeHkuWinreg({
        'S-1-5-18': {'WBOX': ('"%s" --mode=user' % exe, 1)},
        'S-1-5-21-1': {'WBOX': ('"%s" --guard --mode=user' % exe, 1)},
    })
    fu = FakeUser32()
    real_winreg = sys.modules.get('winreg')
    real_admin = uninstall_core.is_admin
    real_ensure = uninstall_core.ensure_admin
    real_target = uninstall_core.resolve_target
    real_task = uninstall_core.resolve_task
    real_uninstall = uninstall_core.uninstall
    real_log = uninstall_core.log_line
    real_ctypes = uninstall_core.ctypes
    try:
        sys.modules['winreg'] = fw
        uninstall_core.is_admin = lambda: True      # 父进程已经是提权副本
        uninstall_core.ensure_admin = lambda: True
        uninstall_core.resolve_target = lambda args: r'C:\Probe'
        uninstall_core.resolve_task = lambda args: 'WBOX'
        uninstall_core.uninstall = (
            lambda target, task, log, issues=None, info=None:
            (info.__setitem__('files_deferred', False)
             or uninstall_core.UNINSTALL_DONE))
        uninstall_core.log_line = lambda msg, path: None
        uninstall_core.ctypes = types.SimpleNamespace(
            windll=types.SimpleNamespace(user32=fu))
        rc = uninstall_core.main(['/S', '/uninstall'])
        check(rc == 0, '静默卸载返回成功（rc=%r）' % rc)
        check(fw.deleted == [('S-1-5-21-1', 'WBOX')],
              '删除匹配的当前用户 Run 值：%r' % (fw.deleted,))
        check('WBOX' in fw.values['S-1-5-18'],
              '系统账户（S-1-5-18）不参与用户自启清理')
        check(fu.messages == [], '/S 卸载不发 MessageBox（%r）' % (fu.messages,))
    finally:
        uninstall_core.is_admin = real_admin
        uninstall_core.ensure_admin = real_ensure
        uninstall_core.resolve_target = real_target
        uninstall_core.resolve_task = real_task
        uninstall_core.uninstall = real_uninstall
        uninstall_core.log_line = real_log
        uninstall_core.ctypes = real_ctypes
        if real_winreg is None:
            sys.modules.pop('winreg', None)
        else:
            sys.modules['winreg'] = real_winreg


def test_autostart_hku_precision():
    print('[12] L3b HKU 精确匹配：只删本安装的 user 模式，拒绝访问不误报')
    import uninstall_core

    real_winreg = sys.modules.get('winreg')
    exe = r'C:\Probe\WBOX.exe'
    logs = []
    fw = FakeHkuWinreg({
        'S-1-5-21-1001': {'WBOX': ('"%s" --guard --mode=user' % exe, 1)},
        'S-1-5-21-1002': {'WBOX': ('"C:\\Other\\WBOX.exe" --mode=user', 1)},
        'S-1-5-21-1003': {'WBOX': ('"%s" --mode=admin' % exe, 1)},
        'S-1-5-21-1004': {'WBOX': ('"%s" --guard --mode=user' % exe, 1)},
        'S-1-5-21-1005': {'WBOX': ('"%s" --guard --mode user' % exe, 1)},
    }, denied=('S-1-5-21-1004',))
    try:
        sys.modules['winreg'] = fw
        ok = uninstall_core.remove_user_autostart(
            r'C:\Probe', lambda m: logs.append(m))
        check(ok is False,
              '有配置单元拒绝访问时返回 False（不误报已清理）')
        check(fw.deleted == [('S-1-5-21-1001', 'WBOX'),
                             ('S-1-5-21-1005', 'WBOX')],
              '精确删除本安装 + user 模式（两种写法）：%r' % (fw.deleted,))
        check('WBOX' in fw.values['S-1-5-21-1002']
              and 'WBOX' in fw.values['S-1-5-21-1003']
              and 'WBOX' in fw.values['S-1-5-21-1004'],
              '其他安装路径 / 管理员模式 / 无权限的值全部保留')
        check(any('S-1-5-21-1002' in m and '保留' in m for m in logs),
              '归属不明的项记录保留原因')
        check(any('S-1-5-21-1004' in m and '拒绝访问' in m for m in logs),
              '拒绝访问记录具体 SID 与原因')

        fw2 = FakeHkuWinreg({
            'S-1-5-21-2001': {'WBOX': ('"%s" --mode=user' % exe, 1)}})
        sys.modules['winreg'] = fw2
        ok2 = uninstall_core.remove_user_autostart(r'C:\Probe',
                                                   lambda m: None)
        check(ok2 is True and fw2.deleted == [('S-1-5-21-2001', 'WBOX')],
              '全部可检查时返回 True 并删除')
    finally:
        if real_winreg is None:
            sys.modules.pop('winreg', None)
        else:
            sys.modules['winreg'] = real_winreg


def test_open_user_settings_guard():
    print('[10] M2 高令牌进程拒绝伪降级；未提权进程才允许重开')
    real_token = runtime_mode.token_admin
    real_subprocess = win_env.subprocess
    calls = []
    try:
        runtime_mode.set_mode('admin')
        win_env.subprocess = types.SimpleNamespace(
            Popen=lambda cmd, **kw: (calls.append((list(cmd), dict(kw)))
                                     or types.SimpleNamespace(pid=1)))
        runtime_mode.token_admin = lambda: True
        ok, why = win_env.open_user_settings()
        check(ok is False and '开始菜单' in why and not calls,
              '高令牌下不 Popen，引导开始菜单：%r' % (why,))
        runtime_mode.token_admin = lambda: False
        ok, _why = win_env.open_user_settings()
        check(ok is True and calls
              and calls[0][0][-2:] == ['--settings', '--mode=user'],
              '同一完整性级别时才真正重开普通模式面板：%r'
              % (calls[0][0][-2:] if calls else None,))
    finally:
        runtime_mode.token_admin = real_token
        win_env.subprocess = real_subprocess


def test_tray_isolation():
    print('[11] L5 托盘消息窗按模式命名，重复启动只唤醒本模式')
    import tray_icon
    try:
        runtime_mode.set_mode('admin')
        t_admin = tray_icon.TrayIcon('probe.ico')
        runtime_mode.set_mode('user')
        t_user = tray_icon.TrayIcon('probe.ico')
        check(t_admin.title == 'WBOX Tray',
              '管理员模式保持旧标题（兼容旧行为）：%r' % t_admin.title)
        check(t_user.title != t_admin.title
              and runtime_mode.object_suffix() in t_user.title,
              '用户模式标题带 SID 后缀：%r' % t_user.title)

        class FakeUser32(object):
            def __init__(self):
                self.found = []
                # 用 lambda（而不是绑定方法）才能给 .argtypes 赋值，
                # _notify_existing_panel 会设置这两个属性。
                self.FindWindowExW = lambda *a: (
                    self.found.append(a[3]) or 0)
                self.FindWindowW = lambda *a: 0
                self.PostMessageW = lambda *a: 1
                self.ShowWindow = lambda *a: 1
                self.SetForegroundWindow = lambda *a: 1

        fu = FakeUser32()
        real_ctypes = win_env.ctypes
        try:
            win_env.ctypes = types.SimpleNamespace(
                windll=types.SimpleNamespace(user32=fu))
            runtime_mode.set_mode('user')
            win_env._notify_existing_panel()
            check(fu.found and fu.found[-1]
                  == runtime_mode.tray_window_title(),
                  '用户模式按带后缀标题查找：%r' % (fu.found,))
            fu.found[:] = []
            runtime_mode.set_mode('admin')
            win_env._notify_existing_panel()
            check(fu.found and fu.found[-1] == 'WBOX Tray',
                  '管理员模式按旧标题查找：%r' % (fu.found,))
        finally:
            win_env.ctypes = real_ctypes
    finally:
        runtime_mode.set_mode('admin')


def test_cfg_first_open():
    print('[13] L3c 首次运行「编辑配置文件」：原子创建 {}，坏 JSON 不覆盖')
    d = tempfile.mkdtemp(prefix='wbox_cfg_')
    real_cfg = ps.CFG
    path = os.path.join(d, 'config.json')
    ps.CFG = path
    try:
        check(sg.ensure_cfg_file is ps.ensure_cfg_file,
              '面板的「编辑配置文件」走统一的创建函数')
        ok, why = ps.ensure_cfg_file()
        check(ok and why == '', '首次调用返回成功（%r）' % (why,))
        with open(path, 'r', encoding='utf-8') as f:
            check(json.load(f) == {}, '创建的是仅含 {} 的初始配置')
        check(not os.path.exists(path + '.tmp'), '没有留下临时文件')

        with open(path, 'w', encoding='utf-8') as f:
            f.write('{"broken":')
        ok2, _why2 = ps.ensure_cfg_file()
        with open(path, 'r', encoding='utf-8') as f:
            body = f.read()
        check(ok2 and body == '{"broken":',
              '已存在的坏 JSON 不被覆盖（%r）' % (body,))

        blocker = os.path.join(d, 'blocker')
        with open(blocker, 'w', encoding='utf-8') as f:
            f.write('x')
        ps.CFG = os.path.join(blocker, 'sub', 'config.json')
        ok3, why3 = ps.ensure_cfg_file()
        check(ok3 is False and why3,
              '无法创建时返回失败与原因，交给界面提示（%r）' % (why3,))
    finally:
        ps.CFG = real_cfg
        shutil.rmtree(d, ignore_errors=True)


def test_pid_alive_exact():
    print('[14] L4b 进程存活探测：PID 列精确匹配，不用子串')
    real_sub = ps.subprocess

    class FakeSub(object):
        PIPE = -1
        DEVNULL = -2

        def __init__(self, out):
            self.out = out

        def run(self, *a, **k):
            return types.SimpleNamespace(stdout=self.out.encode('utf-8'))

    try:
        ps.subprocess = FakeSub('"pythonw.exe","1234","Console","1","9,000 K"\r\n')
        check(ps._pid_alive(123) is False, 'pid=123 不匹配 1234（原实现会误判）')
        ps.subprocess = FakeSub('"WBOX.exe","123","Console","1","9,000 K"\r\n')
        check(ps._pid_alive(123) is True, 'PID 精确相等 + 本程序名才算存活')
        ps.subprocess = FakeSub('"other.exe","123","Console","1","9,000 K"\r\n')
        check(ps._pid_alive(123) is False, 'PID 相同但不是本程序不算')
        ps.subprocess = FakeSub(
            'INFO: No tasks are running which match the specified criteria.\r\n')
        check(ps._pid_alive(123) is False, '查不到的本地化提示不当作命中')

        class Boom(object):
            PIPE = -1
            DEVNULL = -2

            def run(self, *a, **k):
                raise RuntimeError('boom')

        ps.subprocess = Boom()
        check(ps._pid_alive(123) is False, '探测异常保持原语义：False')
    finally:
        ps.subprocess = real_sub


def test_boot_reason_refresh():
    print('[15] L3d 自启切换成功后立即重查并刷新原因')
    real_set = sg.set_autostart
    real_detail = sg.autostart_detail

    class FakeLabel(object):
        def __init__(self):
            self.text = '旧原因'
            self.manager = 'pack'

        def configure(self, **kw):
            if 'text' in kw:
                self.text = kw['text']

        def winfo_manager(self):
            return self.manager

        def pack(self, **kw):
            self.manager = 'pack'

        def pack_forget(self):
            self.manager = ''

    class FakeSwitch(object):
        value = True

        def set_value(self, v):
            self.value = v

    class FakeVar(object):
        def __init__(self):
            self.v = True

        def set(self, v):
            self.v = v

        def get(self):
            return self.v

    class FakeApp(object):
        def __init__(self):
            self.switches = {'boot': FakeSwitch()}
            self.boot_var = FakeVar()
            self.probe = False
            self.boot_initial = False
            self.boot_reason = '旧原因'
            self.boot_note = FakeLabel()
            self._boot_note_pack = {'fill': 'x'}
            self.notes = []
            self.saved = []

        def note(self, msg):
            self.notes.append(msg)

        def _error(self, *a, **k):
            return False

        def save_features(self, *a, **k):
            self.saved.append(True)

    app = FakeApp()
    app._set_boot_reason = types.MethodType(sg.App._set_boot_reason, app)
    app._set_autostart_safe = types.MethodType(
        sg.App._set_autostart_safe, app)
    app._boot_reason_now = types.MethodType(sg.App._boot_reason_now, app)
    try:
        sg.set_autostart = lambda on: (0, '')
        sg.autostart_detail = lambda: (True, '')
        sg.App.on_boot_toggle(app)
        check(app.boot_reason == '' and app.boot_note.manager == '',
              '开启成功后立即清除「已失效」原因（不必重开面板）')
        check(app.saved, '切换成功后仍保存其它设置')

        app.boot_reason = '旧原因'
        app.boot_note.manager = 'pack'
        sg.autostart_detail = lambda: (False, '新的失效原因')
        sg.App.on_boot_toggle(app)
        check(app.boot_reason == '新的失效原因'
              and app.boot_note.text == '新的失效原因',
              '写入后仍不可用时用新原因覆盖旧文案')
    finally:
        sg.set_autostart = real_set
        sg.autostart_detail = real_detail


def test_panel_wake_fallback():
    print('[16] L4b 用户模式重复启动：同 exe + --mode=user 兜底 / 可读提示')
    real_ctypes = win_env.ctypes
    real_time = win_env.time
    real_find = win_env._user_panel_hwnd
    real_same = win_env._same_user_panel_process
    real_path = win_env._process_image_path
    real_cmd = win_env._process_cmdline

    class FakeUser32(object):
        def __init__(self):
            self.shown, self.fg, self.messages = [], [], []
            self.FindWindowExW = lambda *a: 0
            self.FindWindowW = lambda *a: 0
            self.PostMessageW = lambda *a: 1
            self.ShowWindow = lambda *a: self.shown.append(a)
            self.SetForegroundWindow = lambda *a: self.fg.append(a)
            self.MessageBoxW = lambda *a: self.messages.append(a)

    fu = FakeUser32()
    try:
        win_env.ctypes = types.SimpleNamespace(
            windll=types.SimpleNamespace(user32=fu))
        win_env.time = types.SimpleNamespace(sleep=lambda s: None)
        runtime_mode.set_mode('user')

        win_env._user_panel_hwnd = lambda: 4242
        win_env._notify_existing_panel()
        check(bool(fu.shown) and fu.shown[-1][0] == 4242
              and fu.shown[-1][1] == 9
              and bool(fu.fg) and fu.fg[-1][0] == 4242,
              '托盘未就绪时唤醒同一模式的既有主窗口：%r' % (fu.shown,))
        check(fu.messages == [], '成功唤醒时不弹提示')

        fu.shown[:] = []
        fu.fg[:] = []
        win_env._user_panel_hwnd = lambda: 0
        win_env._notify_existing_panel()
        check(bool(fu.messages) and '通知区' in str(fu.messages[-1][1]),
              '确实找不到时给出可读提示，不再无声退出')
        check(fu.shown == [] and fu.fg == [],
              '找不到时不乱显示其他窗口')

        # 枚举层：非主窗口/管理员面板都要跳过，只返回同模式主窗口。
        win_env._user_panel_hwnd = real_find

        class FakeWin32(object):
            def __init__(self):
                self.classes = {10: 'TkTopLevel', 11: 'TkTopLevel',
                                12: 'TkTopLevel'}
                self.titles = {10: 'Console', 11: 'WBOX', 12: 'WBOX'}
                self.GetWindowThreadProcessId = (
                    lambda hwnd, ref: setattr(ref._obj, 'value', hwnd))
                self.GetClassNameW = (
                    lambda hwnd, buf, n: setattr(
                        buf, 'value', self.classes[hwnd]))
                self.GetWindowTextW = (
                    lambda hwnd, buf, n: setattr(
                        buf, 'value', self.titles[hwnd]))
                self.EnumWindows = (
                    lambda cb, lp: [cb(h, lp) for h in (10, 11, 12)])

        fw32 = FakeWin32()
        win_env.ctypes = types.SimpleNamespace(
            windll=types.SimpleNamespace(user32=fw32),
            WINFUNCTYPE=ctypes.WINFUNCTYPE,
            byref=ctypes.byref,
            POINTER=ctypes.POINTER,
            create_unicode_buffer=ctypes.create_unicode_buffer)
        win_env._same_user_panel_process = lambda pid: pid == 12
        check(win_env._user_panel_hwnd() == 12,
              '枚举窗口时跳过非主窗口与管理员面板，只选同模式主窗口')
        win_env._same_user_panel_process = real_same

        win_env._process_image_path = lambda pid: sys.executable
        win_env._process_cmdline = lambda pid: (
            '"%s" --settings --mode=user' % sys.executable)
        check(win_env._same_user_panel_process(11) is True,
              '同 exe + --mode=user 才认作既有普通模式面板')
        win_env._process_cmdline = lambda pid: (
            '"%s" --settings --elevated --mode=admin' % sys.executable)
        check(win_env._same_user_panel_process(11) is False,
              '管理员面板不跨模式唤醒')
        win_env._process_image_path = lambda pid: r'C:\Other\WBOX.exe'
        win_env._process_cmdline = lambda pid: (
            '"C:\\Other\\WBOX.exe" --mode=user')
        check(win_env._same_user_panel_process(11) is False,
              '其他安装路径不唤醒')
        check(win_env._cmdline_is_user_mode('WBOX.exe --mode user') is True,
              '--mode user 分隔写法也识别')
        check(win_env._cmdline_is_user_mode('WBOX.exe --mode=admin') is False,
              '--mode=admin 不识别为用户模式')
    finally:
        win_env.ctypes = real_ctypes
        win_env.time = real_time
        win_env._user_panel_hwnd = real_find
        win_env._same_user_panel_process = real_same
        win_env._process_image_path = real_path
        win_env._process_cmdline = real_cmd
        runtime_mode.set_mode('admin')


def test_selfcheck_fallback():
    print('[3] 自检输出目录不可写：退到桌面，不抛异常')
    fallback = tempfile.mkdtemp(prefix='wbox_desktop_')
    blocker = os.path.join(fallback, 'blocker')
    with open(blocker, 'w', encoding='utf-8') as f:
        f.write('x')
    old_up = os.environ.get('USERPROFILE')
    os.environ['USERPROFILE'] = fallback
    try:
        ret = sg._write_check_file(
            os.path.join(blocker, 'sub', 'selfcheck.txt'),
            ['OK', 'probe'], 'selfcheck.txt')
        check(os.path.isfile(ret) and os.path.normcase(ret).startswith(
            os.path.normcase(os.path.join(fallback, 'Desktop'))),
            '数据目录不可写时写到桌面回退位置：%s' % ret)
    finally:
        if old_up is None:
            os.environ.pop('USERPROFILE', None)
        else:
            os.environ['USERPROFILE'] = old_up


def build_user_app():
    sg.enable_dpi_awareness()
    sg.is_admin = lambda: False
    win_env.is_admin = lambda: False
    root = tk.Tk()
    root.attributes('-alpha', 0.0)
    app = sg.App(root, probe=True, dpi_override=96)
    root.update()
    return root, app


def test_user_panel():
    print('[4] 普通模式面板：真实权限 / 用户目录 / 需管理员跳过可见')
    runtime_mode.set_mode('user')      # 上一组管理员回归切回了 admin
    root, app = build_user_app()
    try:
        check(app.mode_badge.kind == 'admin' and app.mode_badge.ink == 't3',
              '标题栏常驻锁形状态图标（非管理员吃 t3）：%r / %r'
              % (app.mode_badge.kind, app.mode_badge.ink))
        texts = labels(app.main)
        check('需管理员，已跳过' in texts,
              'requires_admin 插件在首页露一行状态，不是消失/加载失败')
        check('v1.2.3' in texts, '普通插件照常显示版本')
        check('管理员插件' in texts, '被跳过的插件名字仍然可见')
        check(not getattr(app.switches.get('adm'), 'enabled', True),
              '被跳过的插件开关不可操作')
        ab_sw = app.switches.get('ab')
        check(ab_sw is not None and getattr(ab_sw, 'enabled', True) is False,
              '开关落在管理员专属键的插件在普通模式置灰')
        check(ab_sw is not None and bool(ab_sw.value) is False,
              '置灰插件显示守护实际值（config 里的 true 不冒充已启用）')
        check('普通用户模式不可用' in texts,
              '置灰原因写在行内，不只在悬停提示里')

        app.toggle_pane()
        root.update()
        st = labels(app.set_inner)
        for need in ('运行环境', '当前权限', '非管理员模式', '启动模式',
                     '普通用户模式', '数据目录', '用户目录', '日志写入'):
            check(need in st, '设置页含「%s」' % need)
        check('以普通用户模式重新打开' not in st,
              '已经在普通模式，不再显示切换入口（不伪造降级）')
        check(bool(app.plugins_ro), '普通模式插件安装/卸载置为只读')
        check(not hasattr(app, 'skins_ro') and '安装皮肤…' not in st,
              'v2.23.0 无皮肤安装入口，普通模式也无此能力')

        # 自启原因标签常驻（空时隐藏）：切换成功后原地刷新即可清除旧原因。
        app._set_boot_reason('探针：旧自启项已失效')
        root.update()
        check(app.boot_note.cget('text') == '探针：旧自启项已失效'
              and bool(app.boot_note.winfo_manager()),
              '失效原因可以原地写入并显示，无需重开面板')
        app._set_boot_reason('')
        root.update()
        check(app.boot_note.cget('text') == ''
              and not app.boot_note.winfo_manager(),
              '原因清除后标签隐藏，不留下空行')

        # v2.19.0 回归：VM 实测真实点击「开机自动启动」不写/不删 HKCU Run。
        # 根因是 build_settings 只把开关放进焦点链，没登记到 self.switches，
        # on_boot_toggle 取不到控件就 return。用真实面板 + 真实 Switch.toggle()
        # 走一遍回调（只替换底层 set_autostart，不碰注册表）。
        boot_sw = app.switches.get('boot')
        check(boot_sw is not None,
              '设置页「开机自动启动」开关已登记，点击回调能取到控件')
        real_set = sg.set_autostart
        real_detail = sg.autostart_detail
        real_probe = app.probe
        real_save = app.save_features
        calls = []
        try:
            sg.set_autostart = lambda on: (calls.append(bool(on)) or (0, ''))
            sg.autostart_detail = lambda: (bool(calls and calls[-1] is True), '')
            app.probe = False
            app.save_features = lambda *a, **k: calls.append('save')
            if boot_sw is not None:
                before = bool(boot_sw.value)
                boot_sw.toggle()
                root.update()
                check(calls and calls[0] == (not before),
                      '真实点击回调把开关新值交给 set_autostart：%r' % (calls,))
                check(bool(boot_sw.value) is (not before),
                      '开关视觉值与写入值同步翻转')
                check('save' in calls, '切换成功后照常保存其它设置')

            # v2.19.0 二次回归：管理员模式 set_autostart 写计划任务可能抛
            # TimeoutExpired/OSError。异常不能被丢进 Tk 事件循环，更不能
            # 留下“开关动了、落盘失败”的假象。
            errs = []
            real_error = app._error
            try:
                def _boom(on):
                    raise OSError('schtasks timeout')

                sg.set_autostart = _boom
                app._error = lambda *a, **k: (errs.append(a) or False)
                before2 = bool(boot_sw.value)
                initial2 = app.boot_initial
                boot_sw.toggle()
                root.update()
                check(bool(boot_sw.value) is before2
                      and app.boot_initial == initial2,
                      '自启写入抛异常：开关视觉与初始值回滚（%r/%r）'
                      % (boot_sw.value, app.boot_initial))
                check('没能设置' in app.boot_reason
                      and 'schtasks timeout' in app.boot_reason,
                      '异常原因写进自启状态标签：%r' % (app.boot_reason,))
                check(bool(errs), '异常没冒进 Tk 事件循环，而是给了可重试提示')

                app.save_features = lambda *a, **k: True
                app.boot_initial = False
                sg.set_autostart = lambda on: (1, 'schtasks timeout')
                boot_sw.set_value(True)
                app.on_boot_toggle()
                root.update()
                check(app.boot_var.get() is False
                      and bool(boot_sw.value) is False
                      and app.boot_initial is False,
                      '自启写入 rc!=0 且放弃重试：变量/开关/初始值都回滚')
                check('没能设置' in app.boot_reason,
                      '写入失败原因写进标签：%r' % (app.boot_reason,))
            finally:
                app._error = real_error
        finally:
            sg.set_autostart = real_set
            sg.autostart_detail = real_detail
            app.probe = real_probe
            app.save_features = real_save

        print('[5] 日志写失败：设置页显示「写入失败」，不静默')
        real_log = sg.LOG
        blocker = os.path.join(TMP_USER, 'log_blocker')
        with open(blocker, 'w', encoding='utf-8') as f:
            f.write('x')
        try:
            sg.LOG = os.path.join(blocker, 'sub', 'guard.log')
            app.log_line('probe', '写不进去的一行')
            check(bool(app.log_fail), '写失败记录原因（%r）' % (app.log_fail,))
            check(app.log_state_lbl.cget('text') == '写入失败',
                  '设置页「日志写入」变为「写入失败」：%r'
                  % app.log_state_lbl.cget('text'))
            check(app.log_state_lbl.winfo_exists(), '面板没有因此崩溃')
        finally:
            sg.LOG = real_log
    finally:
        try:
            root.attributes('-alpha', 1.0)
        except Exception:
            pass
        root.destroy()
        # 还原被 build_user_app() 改写的权限探针，避免全局状态泄漏
        sg.is_admin = _REAL_SG_IS_ADMIN
        win_env.is_admin = _REAL_WIN_IS_ADMIN


def test_admin_panel():
    print('[6] 管理员权限下的面板显示「管理员模式」（is_admin True 情形）')
    runtime_mode.reset_for_tests()
    runtime_mode.set_mode('admin')
    sys.argv = ['abg_main.py', '--settings', '--mode=admin']
    for _m in ('settings_gui', 'panel_env', 'win_env', 'panel_state',
               'ui_gfx', 'ui_widgets'):
        sys.modules.pop(_m, None)
    import settings_gui as sg2
    import win_env as win_env2
    sg2.enable_dpi_awareness()
    sg2.is_admin = lambda: True
    win_env2.is_admin = lambda: True
    root = tk.Tk()
    root.attributes('-alpha', 0.0)
    try:
        app = sg2.App(root, probe=True, dpi_override=96)
        root.update()
        check(app.mode_badge.kind == 'admin' and app.mode_badge.ink == 'inv',
              '标题栏锁形状态图标管理员吃强调色：%r / %r'
              % (app.mode_badge.kind, app.mode_badge.ink))
        app.toggle_pane()
        root.update()
        st = [w.cget('text') for w in sg2.walk(app.set_inner)
              if isinstance(w, tk.Label)]
        check('当前权限' in st and '管理员模式' in st,
              '设置页当前权限 = 管理员模式')
        check('数据目录' in st and '程序目录' in st,
              '管理员模式数据目录说明为「程序目录」')
        check('以普通用户模式重新打开' not in st,
              '高令牌管理员模式不再提供 Popen 伪降级入口')
        check(any('开始菜单' in t and '普通用户' in t for t in st),
              '明确引导使用开始菜单的普通用户快捷方式')
        check('配色' in st and '暖灰' in st,
              '管理员模式可切内置配色（无回归）')
    finally:
        try:
            root.attributes('-alpha', 1.0)
        except Exception:
            pass
        root.destroy()
        sg2.is_admin = _REAL_SG_IS_ADMIN         # 这两处都是模块级全局
        win_env2.is_admin = _REAL_WIN_IS_ADMIN   # 不把伪造的 True 留给后续用例


def main():
    try:
        test_heartbeat_reason()
        test_selfcheck_fallback()
        test_user_panel()
        test_admin_panel()
        test_diagnostics_needs_admin()
        test_uninstall_branches()
        test_uninstall_autostart()
        test_open_user_settings_guard()
        test_tray_isolation()
        test_cfg_first_open()
        test_pid_alive_exact()
        test_boot_reason_refresh()
        test_panel_wake_fallback()
        test_autostart_hku_precision()
    finally:
        sys.argv = _argv
        runtime_mode.set_mode('admin')
        runtime_mode.reset_for_tests()
        # guard_beat 不在 runner 的 RESET_MODULES 里：本文件以普通模式 import
        # 了它，必须把默认管道名恢复成管理员模式，否则后跑的测试会连错管道。
        try:
            guard_beat.PIPE_NAME = runtime_mode.pipe_name()
        except Exception:
            pass
    print('')
    if FAILED:
        print('FAILED %d：%s' % (len(FAILED), FAILED))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
