# -*- coding: utf-8 -*-
"""v2.19.0 收尾回归：卸载「说完成但其实没删干净」+ GUI 安装器日志 sink。

全部离线、只在临时目录里动作：
  [1] target_processes：映像路径必须完全相等，命令行 argv[0] 二次校验
  [2] _remove_install_dir：DONE / DEFERRED（本进程占用）/ FAILED 三种结果
  [3] cleanup_script / schedule_cleanup：等 PID、重试、% 转义、脚本真的能删目录
  [3b] TEMP 缺失/不可写/含空格与 %：脚本必须能落盘，否则报 FAILED
  [4] uninstall()：停不掉进程 -> FAILED；系统项失败 -> INCOMPLETE
  [5] uninstall_core.main()：提权成功父进程不再卸载；文案与退出码 0/2/1
  [6] setup_abg 的 /UNINSTALL 分支：和主入口同一口径
  [8] log_line：接受「有 write() 的对象」（GUI 的 _GuiLog）与路径/回调

用法：C:\\Python38\\python.exe test\\test_uninstall_residue.py
"""
import contextlib
import ctypes
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import types

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'installer'))

import uninstall_core as uc  # noqa: E402
import setup_abg  # noqa: E402

PASSED = []
FAILED = []
TMP = tempfile.mkdtemp(prefix='abg_uninst_residue_')
LOG = os.path.join(TMP, 'setup.log')


def _say(text):
    """控制台代码页（GBK）表示不了 emoji 时也不能让测试自己崩。"""
    try:
        print(text)
    except Exception:
        try:
            print(text.encode('ascii', 'backslashreplace').decode('ascii'))
        except Exception:
            pass


def step(cond, msg):
    if cond:
        PASSED.append(msg)
        _say('  ok   ' + msg)
    else:
        FAILED.append(msg)
        _say('  FAIL ' + msg)


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, 'w', encoding='utf-8') as f:
        f.write(text)


def lock_open(path):
    """打开一个文件并保持句柄：Windows 下 rmtree 删不掉它。"""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    f = open(path, 'w')
    f.write('locked')
    f.flush()
    return f


class FakePS(object):
    """按 PowerShell 命令内容返回预设输出（CIM / Get-Process 两条路）。"""

    def __init__(self, cim=None, proc_lines=None):
        self.cim = cim
        self.proc_lines = proc_lines
        self.calls = []

    def __call__(self, cmd, timeout=30):
        self.calls.append(cmd)
        if 'Get-CimInstance' in cmd:
            if self.cim is None:
                return 1, ''
            return 0, self.cim
        if self.proc_lines is None:
            return 1, ''
        return 0, '\n'.join(self.proc_lines)


class FakeWinreg(object):
    """替换 sys.modules['winreg']：卸载流程的任何注册表动作都只落这里。"""

    HKEY_LOCAL_MACHINE = 0x80000002
    HKEY_USERS = 0x80000003
    KEY_QUERY_VALUE = 0x0001
    KEY_SET_VALUE = 0x0002
    REG_SZ = 1

    def __init__(self, uninstall_key_present=False):
        self.uninstall_key_present = uninstall_key_present
        self.delete_attempts = []
        self.open_attempts = []

    def OpenKey(self, root, path, *a):
        self.open_attempts.append(path)
        if path == uc.UNINST_KEY and self.uninstall_key_present:
            return object()
        raise FileNotFoundError(path)

    def DeleteKey(self, root, path):
        self.delete_attempts.append(path)
        raise FileNotFoundError(path)

    def CloseKey(self, key):
        pass


@contextlib.contextmanager
def fake_winreg(uninstall_key_present=False):
    """断言的本质：真实 winreg 根本不在这条链上。"""
    real = sys.modules.get('winreg')
    fw = FakeWinreg(uninstall_key_present)
    sys.modules['winreg'] = fw
    try:
        yield fw
    finally:
        if real is None:
            sys.modules.pop('winreg', None)
        else:
            sys.modules['winreg'] = real


def test_target_processes():
    print('[1] target_processes：只认精确映像路径，命令行可读时再校验 argv[0]')
    target = r'C:\Program Files\WBOX'
    want = os.path.join(target, 'WBOX.exe')
    rows = [
        {'ProcessId': 101, 'ExecutablePath': want,
         'CommandLine': '"%s" --guard' % want},
        {'ProcessId': 102, 'ExecutablePath': want,
         'CommandLine': '"C:\\Other\\WBOX.exe" --guard'},      # argv0 不符
        {'ProcessId': 103, 'ExecutablePath': r'C:\Program Files\WBOX2\WBOX.exe',
         'CommandLine': '"C:\\Program Files\\WBOX2\\WBOX.exe" --guard'},
        {'ProcessId': 104, 'ExecutablePath': want, 'CommandLine': None},
        {'ProcessId': 0, 'ExecutablePath': want, 'CommandLine': None},
        {'ProcessId': 'x', 'ExecutablePath': want},
    ]
    fake = FakePS(cim=json.dumps(rows))
    real_ps = uc.ps
    try:
        uc.ps = fake
        got = uc.target_processes(target)
        pids = [p['pid'] for p in got]
        step(pids == [101, 104],
             '命中精确路径且 argv[0] 一致的进程：%r' % (pids,))
        step(103 not in pids, '相邻目录 WBOX2 不被当成目标（旧前缀匹配误杀）')
        step(102 not in pids, '映像路径相同但命令行 argv0 指向别处：拒绝')
        step(uc.guard_pids(target) == [101, 104],
             'guard_pids 与 target_processes 同源：%r' % (uc.guard_pids(target),))
        step('Get-CimInstance' in fake.calls[0]
             and "WBOX.exe" in fake.calls[0],
             'CIM 过滤按映像名 WBOX.exe（不是全盘扫）')

        # 单条结果（ConvertTo-Json 对 1 个对象给 dict）
        uc.ps = FakePS(cim=json.dumps(rows[0]))
        step([p['pid'] for p in uc.target_processes(target)] == [101],
             'CIM 返回单个对象（dict）也能解析')

        # CIM 不可用 -> Get-Process 兜底，仍按完整路径比较
        uc.ps = FakePS(cim=None, proc_lines=[
            '201|%s' % want, '202|%s' % r'C:\Program Files\WBOX2\WBOX.exe',
            'oops|%s' % want])
        got2 = uc.target_processes(target)
        step([p['pid'] for p in got2] == [201],
             'CIM 不可用退回 Get-Process：仍只留精确路径（%r）'
             % ([p['pid'] for p in got2],))
        step(all('Get-Process' in c or 'Get-CimInstance' in c
                 for c in uc.ps.calls), '兜底查询仍是只读枚举')

        # 旧名迁移：exe 名可替换
        uc.ps = FakePS(cim=json.dumps([
            {'ProcessId': 301,
             'ExecutablePath': os.path.join(target, 'Wingman.exe'),
             'CommandLine': '"%s"' % os.path.join(target, 'Wingman.exe')}]))
        step([p['pid'] for p in uc.target_processes(target, 'Wingman.exe')]
             == [301], 'exe 参数支持旧名 Wingman.exe（迁移用）')
        step('Name=\'Wingman.exe\'' in uc.ps.calls[0],
             'CIM 过滤跟着换成 Wingman.exe')
    finally:
        uc.ps = real_ps


def test_remove_install_dir():
    print('[2] _remove_install_dir：DONE / DEFERRED / FAILED 三种结果')
    real_sched = uc.schedule_cleanup
    sched = []
    try:
        # (a) 可删且本进程在目录外 -> DONE
        t = os.path.join(TMP, 'inst_a')
        write(os.path.join(t, 'WBOX.exe'), 'x')
        write(os.path.join(t, 'plugins', 'p', 'plugin.py'), 'y')
        st = uc._remove_install_dir(t, LOG, me=os.path.join(TMP, 'elsewhere.exe'))
        step(st == uc.UNINSTALL_DONE and not os.path.isdir(t),
             '本进程不在目录内且删除成功 -> DONE，目录已消失')

        # (b) 本进程在目录内、文件被自己占用 -> 交棒给退出后脚本 -> DEFERRED
        t = os.path.join(TMP, 'inst_b')
        write(os.path.join(t, 'WBOX.exe'), 'x')
        fh = lock_open(os.path.join(t, 'python38.dll'))
        try:
            uc.schedule_cleanup = lambda target, log=None, **k: (
                sched.append(target) or True)
            st = uc._remove_install_dir(
                t, LOG, me=os.path.join(t, 'WBOX.exe'))
            step(st == uc.UNINSTALL_DEFERRED,
                 '本进程占用导致删不掉 -> DEFERRED（不是 DONE）：%r' % (st,))
            step(os.path.isdir(t), 'DEFERRED 时目录确实还在，没有谎报已删')
            step(sched == [t], 'DEFERRED 时确实安排了一次退出后清理：%r' % (sched,))

            # (c) 交棒也失败 -> FAILED
            uc.schedule_cleanup = lambda target, log=None, **k: False
            st = uc._remove_install_dir(
                t, LOG, me=os.path.join(t, 'WBOX.exe'))
            step(st == uc.UNINSTALL_FAILED,
                 '删不掉又交不了棒 -> FAILED（不是 DONE）：%r' % (st,))
        finally:
            fh.close()

        # (d) 目录外但被别的进程锁住 -> FAILED
        t = os.path.join(TMP, 'inst_d')
        write(os.path.join(t, 'WBOX.exe'), 'x')
        fh = lock_open(os.path.join(t, 'log.txt'))
        try:
            st = uc._remove_install_dir(t, LOG,
                                        me=os.path.join(TMP, 'elsewhere.exe'))
            step(st == uc.UNINSTALL_FAILED,
                 '外部占用删不干净 -> FAILED：%r' % (st,))
        finally:
            fh.close()

        # (e) 工作目录在安装目录内：Windows 会拒绝删除“任何进程的 cwd”，
        #     必须先切走；否则 exe 在 %TEMP% 也删不掉目标目录。
        old_cwd = os.getcwd()
        t = os.path.join(TMP, 'inst_e')
        write(os.path.join(t, 'WBOX.exe'), 'x')
        try:
            os.chdir(t)
            st = uc._remove_install_dir(t, LOG,
                                        me=os.path.join(TMP, 'elsewhere.exe'))
            step(st == uc.UNINSTALL_DONE and not os.path.isdir(t),
                 'cwd 在目标目录内 -> 先切走再删，返回 DONE：%r' % (st,))
            step(os.path.normcase(os.getcwd()) != os.path.normcase(t),
                 '删除后 cwd 已不在目标目录：%r' % (os.getcwd(),))
        finally:
            os.chdir(old_cwd)
    finally:
        uc.schedule_cleanup = real_sched
        # 日志里不能出现「已删除目录」这种与结果矛盾的句子
    try:
        with open(LOG, encoding='utf-8') as f:
            txt = f.read()
    except OSError:
        txt = ''
    step('已删除目录：%s' % os.path.join(TMP, 'inst_b') not in txt,
         'DEFERRED/FAILED 的目录不会写「已删除目录」')


def test_cleanup_script():
    print('[3] cleanup_script / schedule_cleanup：等 PID、重试、能真的删目录')
    script = uc.cleanup_script(4321, r'C:\A%B\WBOX', r'C:\T\a%b.log')
    step('set "PID=4321"' in script, '脚本里钉住卸载进程 PID')
    step('WindowsPowerShell' in script and 'Get-Process -Id $p' in script
         and '$p=%PID%' in script,
         '用 PowerShell 按 PID 等进程退出（脱离控制台时 tasklist|find 会卡死）')
    step('-NonInteractive' in script and '-ErrorAction SilentlyContinue' in script
         and '$n -lt 1200' in script,
         '等待带超时上限，且不弹交互提示')
    step('ping.exe" -n 2 127.0.0.1' in script and 'timeout.exe' not in script,
         '延时用 ping 不用 timeout（无控制台会立即退出）')
    step('cd /d "%SystemRoot%"' in script
         and script.index('cd /d "%SystemRoot%"')
         < script.index('rmdir /s /q "%TARGET%"'),
         '脚本先切离继承来的 cwd（cwd 在目标目录会让 rmdir 拒绝访问）')
    step('rmdir /s /q "%TARGET%"' in script
         and 'set /a N+=1' in script and 'if %N% GEQ 20' in script,
         '删除失败会重试（20 次上限）')
    step('C:\\A%%B\\WBOX' in script and 'C:\\T\\a%%b.log' in script,
         '路径里的 % 写成 %%（批处理二次展开）')
    step(script.count('del /f /q "%~f0"') == 2
         and 'cleanup done' in script and 'cleanup incomplete' in script,
         '成功/失败都删脚本自身并写日志')

    # 真实跑一遍：PID 用一个不存在的值，等待循环立即结束，目标目录必须消失
    victim = os.path.join(TMP, 'victim_dir')
    write(os.path.join(victim, 'sub', 'f.txt'), 'x')
    log2 = os.path.join(TMP, 'cleanup.log')
    real_tmp = uc.tempfile
    try:
        uc.tempfile = types.SimpleNamespace(gettempdir=lambda: TMP)
        ok = uc.schedule_cleanup(victim, LOG, pid=999999, log_path=log2)
        step(ok, 'schedule_cleanup 交棒成功')
        bat = os.path.join(TMP, 'wbox_cleanup_999999.cmd')
        step(os.path.isfile(bat), '清理脚本落在 %%TEMP%%：%s' % bat)
        deadline = time.time() + 20
        while os.path.isdir(victim) and time.time() < deadline:
            time.sleep(0.5)
        step(not os.path.isdir(victim),
             '脱离的 cmd 真的把目标目录删掉了（含子目录）')
        deadline = time.time() + 5
        while os.path.isfile(bat) and time.time() < deadline:
            time.sleep(0.2)
        step(not os.path.isfile(bat), '脚本执行完自删（不留在 %TEMP%）')
        try:
            with open(log2, encoding='utf-8') as f:
                log_txt = f.read()
        except OSError:
            log_txt = ''
        step('cleanup done' in log_txt, '清理结果写进日志：%r' % log_txt.strip())

        # 目标进程还活着时不能提前删：拿一个真实的 cmd 子进程当"卸载进程"，
        # 它退出前目录必须原样在，退出后自动消失。
        victim2 = os.path.join(TMP, 'victim_wait')
        write(os.path.join(victim2, 'sub', 'f.txt'), 'x')
        dummy = subprocess.Popen(
            [os.path.join(os.environ.get('SystemRoot', r'C:\Windows'),
                          'System32', 'cmd.exe'),
             '/c', 'ping -n 5 127.0.0.1 >nul'])
        try:
            ok2 = uc.schedule_cleanup(victim2, LOG, pid=dummy.pid,
                                      log_path=os.path.join(TMP, 'wait.log'))
            step(ok2, '按真实存活 PID 交棒成功')
            time.sleep(2)
            step(os.path.isdir(victim2),
                 '目标进程还在时目录不会被提前删除')
            dummy.wait()
            deadline = time.time() + 25
            while os.path.isdir(victim2) and time.time() < deadline:
                time.sleep(0.5)
            step(not os.path.isdir(victim2),
                 '目标进程退出后目录被清理脚本删除')
        finally:
            if dummy.poll() is None:
                dummy.kill()
                dummy.wait()
    finally:
        uc.tempfile = real_tmp
        for p in (os.path.join(TMP, 'wbox_cleanup_999999.cmd'), victim,
                  os.path.join(TMP, 'wbox_cleanup_%d.cmd' % dummy.pid)
                  if 'dummy' in dir() else '',
                  victim2 if 'victim2' in dir() else ''):
            if not p:
                continue
            try:
                if os.path.isdir(p):
                    shutil.rmtree(p, ignore_errors=True)
                elif os.path.isfile(p):
                    os.remove(p)
            except OSError:
                pass


def test_temp_robustness():
    print('[3b] 清理脚本落盘：TEMP 缺失/不可写/含空格与 % 都不许谎报 DEFERRED')
    real_dirs = uc._script_dirs
    real_tmp = uc.tempfile
    spaced = os.path.join(TMP, 'temp with space %41%')
    victim = os.path.join(TMP, 'space %victim', 'inst')
    log3 = os.path.join(spaced, 'cleanup.log')
    try:
        # (a) 路径清洗：% 加倍；CR/LF 属于不可安全表示字符，直接拒绝
        got = uc._batch_escape('C:\\A%B')
        step(got == 'C:\\A%%B',
             '批处理转义：%% 加倍（%r）' % (got,))
        for bad in ('C:\\a\r\nb', 'C:\\a\nb'):
            try:
                uc._batch_escape(bad)
                rejected = False
            except ValueError:
                rejected = True
            step(rejected, 'CR/LF 不再静默删除，而是拒绝：%r' % (bad,))

        # (b) 所有候选目录都不可用 -> 明确失败，不返回 DEFERRED
        blocker = os.path.join(TMP, 'blocker_file')
        write(blocker, 'x')
        bad = [os.path.join(blocker, 'no1'), os.path.join(blocker, 'no2')]
        uc._script_dirs = lambda: list(bad)
        step(uc._writable_script_dir(LOG) == '',
             '候选目录不可创建/不可写 -> 返回空串')
        with open(LOG, encoding='utf-8') as f:
            txt = f.read()
        step('找不到可写的临时目录' in txt and 'no1' in txt,
             '日志给出真实尝试路径与原因，而不是只抛个异常')

        t = os.path.join(TMP, 'inst_bad_tmp')
        write(os.path.join(t, 'WBOX.exe'), 'x')
        fh = lock_open(os.path.join(t, 'python38.dll'))
        try:
            st = uc._remove_install_dir(
                t, LOG, me=os.path.join(t, 'WBOX.exe'))
            step(st == uc.UNINSTALL_FAILED,
                 '跑在安装目录里 + 脚本无处可写 -> FAILED（不是 DEFERRED）：%r'
                 % (st,))
            with open(LOG, encoding='utf-8') as f:
                txt = f.read()
            step('无法安排退出后清理' in txt,
                 '日志明说无法安排退出后清理，不承诺「关闭后自动删除」')
        finally:
            fh.close()

        # (c) TEMP 带空格与 %：脚本照常创建、执行、自删
        uc._script_dirs = real_dirs        # 恢复候选目录，只换 TEMP
        os.makedirs(spaced, exist_ok=True)
        write(os.path.join(victim, 'sub', 'f.txt'), 'x')
        uc.tempfile = types.SimpleNamespace(gettempdir=lambda: spaced)
        ok = uc.schedule_cleanup(victim, LOG, pid=999999, log_path=log3)
        bat = os.path.join(spaced, 'wbox_cleanup_999999.cmd')
        step(ok and os.path.isfile(bat),
             '含空格/百分号的 TEMP 里成功创建并启动脚本：%s' % bat)
        deadline = time.time() + 20
        while os.path.isdir(victim) and time.time() < deadline:
            time.sleep(0.5)
        step(not os.path.isdir(victim),
             '含 % 的目标路径经批处理转义后被正确删除')
        deadline = time.time() + 5
        while os.path.isfile(bat) and time.time() < deadline:
            time.sleep(0.2)
        step(not os.path.isfile(bat), '脚本跑完自删')
        with open(log3, encoding='utf-8') as f:
            txt = f.read()
        step('cleanup done' in txt and '%' in txt,
             '日志记录了含 %% 的真实目标路径：%r' % txt.strip())
    finally:
        uc._script_dirs = real_dirs
        uc.tempfile = real_tmp
        for p in (os.path.join(spaced, 'wbox_cleanup_999999.cmd'),
                  victim, os.path.join(TMP, 'space %victim')):
            try:
                if os.path.isdir(p):
                    shutil.rmtree(p, ignore_errors=True)
                elif os.path.isfile(p):
                    os.remove(p)
            except OSError:
                pass


def test_cleanup_creation_fallback():
    print('[3g] 落盘失败换候选目录 / 短路径 TEMP / Popen 失败不谎报')
    real_dirs = uc._script_dirs
    real_write = uc._write_cleanup_script
    real_popen = uc.subprocess.Popen
    bad = os.path.join(TMP, 'fallback_bad')
    good = os.path.join(TMP, 'fallback_good')
    short = os.path.join(TMP, 'TEMP~1.DES')
    logf = os.path.join(TMP, 'fallback.log')
    victim = os.path.join(TMP, 'fallback_victim')
    try:
        os.makedirs(bad, exist_ok=True)
        os.makedirs(good, exist_ok=True)
        os.makedirs(short, exist_ok=True)
        write(os.path.join(victim, 'sub', 'f.txt'), 'x')

        # (a) 第一个候选探针可写、真正落盘 FileNotFoundError(2) -> 换下一个
        def _flaky(bat, content):
            if os.path.dirname(bat) == bad:
                raise FileNotFoundError(2, '模拟杀软吃掉脚本', bat)
            return real_write(bat, content)

        uc._script_dirs = lambda: [bad, good]
        uc._write_cleanup_script = _flaky
        ok = uc.schedule_cleanup(victim, logf, pid=999993, log_path=logf)
        step(ok is True, '首候选落盘失败后改用次候选成功（不是直接 FAILED）')
        step(os.path.isfile(os.path.join(good, 'wbox_cleanup_999993.cmd')),
             '脚本确实落在可写的次候选目录')
        deadline = time.time() + 20
        while os.path.isdir(victim) and time.time() < deadline:
            time.sleep(0.4)
        step(not os.path.isdir(victim), '次候选脚本真实删除了目标目录')
        with open(logf, encoding='utf-8') as f:
            txt = f.read()
        step('cleanup done' in txt, '业务日志仍记录 cleanup done')

        # (b) 短路径风格 TEMP（TEMP~1.DES）可正常创建/执行
        victim2 = os.path.join(TMP, 'fallback_short_victim')
        write(os.path.join(victim2, 'f.txt'), 'x')
        uc._script_dirs = lambda: [short]
        uc._write_cleanup_script = real_write
        log2 = os.path.join(TMP, 'fallback_short.log')
        ok2 = uc.schedule_cleanup(victim2, log2, pid=999994, log_path=log2)
        step(ok2 is True, '短路径形态目录（TEMP~1.DES）仍能创建清理脚本')
        deadline = time.time() + 20
        while os.path.isdir(victim2) and time.time() < deadline:
            time.sleep(0.4)
        step(not os.path.isdir(victim2), '短路径候选下的脚本真实删除了目标')

        # (c) Popen 失败 -> False，且不留下半成品 .cmd
        victim3 = os.path.join(TMP, 'fallback_popen_victim')
        write(os.path.join(victim3, 'f.txt'), 'x')
        uc._script_dirs = lambda: [good]

        def _boom(*a, **k):
            raise OSError(5, '无法启动 cmd')

        uc.subprocess.Popen = _boom
        ok3 = uc.schedule_cleanup(victim3, os.path.join(TMP, 'fallback_popen.log'),
                                  pid=999995,
                                  log_path=os.path.join(TMP, 'fallback_popen.log'))
        step(ok3 is False, 'Popen 启动失败 -> 返回 False（调用方报 FAILED）')
        step(not os.path.isfile(os.path.join(good, 'wbox_cleanup_999995.cmd')),
             '启动失败不留半成品脚本')
        step(os.path.isdir(victim3), '启动失败不假装已安排删除')
    finally:
        uc._script_dirs = real_dirs
        uc._write_cleanup_script = real_write
        uc.subprocess.Popen = real_popen
        for p in (bad, good, short, victim, victim2,
                  os.path.join(TMP, 'fallback_short_victim'),
                  os.path.join(TMP, 'fallback_popen_victim')):
            shutil.rmtree(p, ignore_errors=True)
        for n in ('wbox_cleanup_999993.cmd', 'wbox_cleanup_999994.cmd',
                  'wbox_cleanup_999995.cmd'):
            for d in (bad, good, short):
                try:
                    os.remove(os.path.join(d, n))
                except OSError:
                    pass


def test_stop_guard():
    print('[2b] stop_guard：精确匹配才杀；路径不可读/枚举失败快速失败')
    target = os.path.join(TMP, 'stop_guard_inst')
    os.makedirs(target, exist_ok=True)
    want = os.path.join(target, 'WBOX.exe')
    real_ps = uc.ps
    real_close = uc.close_panel_windows
    real_run = uc.run
    real_sleep = uc.time.sleep
    real_tray = sys.modules.get('tray_clean')
    kills = []
    try:
        uc.time.sleep = lambda s: None
        uc.close_panel_windows = lambda target, exe=None: 0
        uc.run = lambda args, timeout=120, check=False: (
            kills.append(list(args)) or (0, ''))
        fake_tray = types.ModuleType('tray_clean')
        fake_tray.nudge = lambda: None
        sys.modules['tray_clean'] = fake_tray

        # (a) 精确路径命中 -> taskkill 后消失 -> True
        calls = []

        class SeqPS(object):
            def __call__(self, cmd, timeout=30):
                calls.append(cmd)
                if 'Get-CimInstance' not in cmd:
                    return 1, ''
                if any('999991' in str(k) for k in kills):
                    return 0, '{"done":true,"rows":[]}'
                return 0, json.dumps([{
                    'ProcessId': 999991, 'ExecutablePath': want,
                    'CommandLine': '"%s" --guard' % want}])

        uc.ps = SeqPS()
        step(uc.stop_guard(target) is True, '精确命中并成功 taskkill -> True')
        step(kills and kills[0][-1] == '999991',
             '只对精确匹配 PID 执行 taskkill：%r' % (kills,))

        # (b) Path 为空：不杀、不当成本安装守护、快速 True
        kills[:] = []
        uc.ps = FakePS(cim=json.dumps([
            {'ProcessId': 1720, 'ExecutablePath': '', 'CommandLine': ''}]),
            proc_lines=[])
        out = []
        with contextlib.redirect_stdout(types.SimpleNamespace(
                write=lambda s: out.append(s), flush=lambda: None)):
            got = uc.stop_guard(target)
        step(got is True, '路径不可读的同名进程不阻塞卸载（不当作本安装守护）')
        step(kills == [], '路径不可读时绝不盲目 taskkill（VM PID 1720 场景）')
        step('1720' in ''.join(out) and '无法读取映像路径' in ''.join(out),
             '诊断输出点名 PID 与原因：%r' % (''.join(out).strip(),))

        # (c) 枚举失败：不能谎报已停止，快速 False
        kills[:] = []

        class DeadPS(object):
            def __call__(self, cmd, timeout=30):
                return -1, 'timeout'

        uc.ps = DeadPS()
        step(uc.stop_guard(target) is False,
             'WMI/Get-Process 都不可用 -> False（不谎报已停止）')
        step(kills == [], '枚举失败时不做任何 taskkill')

        # (d) 精确命中但 taskkill 无效 -> False，点名 PID
        kills[:] = []
        uc.ps = FakePS(cim=json.dumps([{
            'ProcessId': 999992, 'ExecutablePath': want,
            'CommandLine': '"%s" --guard' % want}]))
        out2 = []
        with contextlib.redirect_stdout(types.SimpleNamespace(
                write=lambda s: out2.append(s), flush=lambda: None)):
            got2 = uc.stop_guard(target)
        step(got2 is False, '杀不掉时返回 False（调用方按未完成处理）')
        step(kills and kills[0][-1] == '999992' and '999992' in ''.join(out2),
             '失败诊断点名仍未退出的 PID')
    finally:
        uc.ps = real_ps
        uc.close_panel_windows = real_close
        uc.run = real_run
        uc.time.sleep = real_sleep
        if real_tray is None:
            sys.modules.pop('tray_clean', None)
        else:
            sys.modules['tray_clean'] = real_tray
        shutil.rmtree(target, ignore_errors=True)


def test_scan_untrusted_empty():
    print("[2c] CIM 空枚举不能证明完成：兜底失败必须 ok=False、stop_guard 不杀")
    target = os.path.join(TMP, 'scan_untrusted')
    os.makedirs(target, exist_ok=True)
    want = os.path.join(target, 'WBOX.exe')
    real_ps = uc.ps
    real_close = uc.close_panel_windows
    real_run = uc.run
    real_sleep = uc.time.sleep
    real_tray = sys.modules.get('tray_clean')
    kills = []
    try:
        # (a) CIM rc=0 但输出 '[]'（没有完成标记）+ 兜底失败 -> 不可信
        fake = FakePS(cim='[]', proc_lines=None)
        uc.ps = fake
        matched, unknown, ok = uc._scan_processes(target)
        step(matched == [] and unknown == [] and ok is False,
             "CIM (0,'[]') + Get-Process 失败 -> ok=False（不能当零匹配）")
        step(len(fake.calls) == 2
             and any('Get-Process' in c for c in fake.calls),
             '空数组不是完成标记，必须再跑一次兜底：%d 次' % len(fake.calls))
        step('done=$true' in fake.calls[0] and 'exit 3' in fake.calls[0]
             and "ErrorActionPreference='Stop'" in fake.calls[0],
             'CIM 脚本带完成标记，WMI 异常走 catch 非零退出（不再被吞）')
        step('done=$true' in fake.calls[1] and 'exit 3' in fake.calls[1]
             and "ErrorActionPreference='Stop'" in fake.calls[1],
             'Get-Process 兜底同样带完成标记/非零退出，空输出不再等于成功')
        step('-ErrorAction SilentlyContinue' in fake.calls[1]
             and '-ErrorVariable +ev' in fake.calls[1]
             and 'ObjectNotFound' in fake.calls[1],
             '兜底收集错误变量，仅 ObjectNotFound 视为合法零匹配，其它错误 exit 3')

        # 同一场景下 stop_guard：False、不 taskkill、诊断“无法枚举”
        kills[:] = []
        uc.close_panel_windows = lambda target, exe=None: 0
        uc.run = lambda args, timeout=120, check=False: (
            kills.append(list(args)) or (0, ''))
        uc.time.sleep = lambda s: None
        fake_tray = types.ModuleType('tray_clean')
        fake_tray.nudge = lambda: None
        sys.modules['tray_clean'] = fake_tray
        out = []
        with contextlib.redirect_stdout(types.SimpleNamespace(
                write=lambda s: out.append(s), flush=lambda: None)):
            got = uc.stop_guard(target)
        text = ''.join(out)
        step(got is False,
             'CIM 空枚举且兜底失败 -> stop_guard False（不谎报已停止）')
        step(kills == [], '未确认枚举完成时绝不 taskkill')
        step('无法枚举目标进程' in text and '未完成处理' in text,
             '诊断写明无法枚举/按未完成：%r' % (text.strip(),))

        # (b) 可信零匹配一：CIM 带 done 标记的空枚举，无需再兜底
        fake2 = FakePS(cim='{"done":true,"rows":[]}', proc_lines=None)
        uc.ps = fake2
        matched, unknown, ok = uc._scan_processes(target)
        step(ok is True and matched == [] and unknown == [],
             'CIM done=true 的空枚举 = 可信零匹配')
        step(not any('Get-Process' in c for c in fake2.calls),
             'CIM 已证明枚举完成时不再兜底（%r）' % (fake2.calls,))

        # (c0) 兜底 rc=0 但完全没有输出：旧实现把它当可信零匹配。空输出
        #      无法区分“真的零匹配”和脚本异常未输出，必须不可信。
        fake3a = FakePS(cim='[]', proc_lines=[])
        uc.ps = fake3a
        matched, unknown, ok = uc._scan_processes(target)
        step(ok is False and matched == [] and unknown == [],
             'CIM [] + 兜底 rc=0 空输出 -> ok=False（空输出不再当成功）')
        kills[:] = []
        out = []
        with contextlib.redirect_stdout(types.SimpleNamespace(
                write=lambda s: out.append(s), flush=lambda: None)):
            got = uc.stop_guard(target)
        text = ''.join(out)
        step(got is False and kills == [],
             '兜底空输出 -> stop_guard False 且绝不 taskkill')
        step('无法枚举目标进程' in text and '未完成处理' in text,
             '兜底空输出的诊断仍按无法枚举/未完成')

        # (c) 可信零匹配二：CIM '[]' 不可信，但 Get-Process 兜底输出
        #     done 标记的空 rows，证明枚举完整
        fake3 = FakePS(cim='[]',
                       proc_lines=['{"done":true,"rows":[]}'])
        uc.ps = fake3
        matched, unknown, ok = uc._scan_processes(target)
        step(ok is True and matched == [] and unknown == [],
             'CIM 空枚举 + 兜底 done=true rows=[] -> 可信零匹配')
        step(len(fake3.calls) == 2,
             '兜底确实执行了一次：%d 次' % len(fake3.calls))

        # (c2) 兜底 done 标记 + 非空 rows：解析 "pid|path" 且精确匹配
        fake3b = FakePS(cim='[]', proc_lines=[json.dumps(
            {'done': True, 'rows': ['999998|' + want]})])
        uc.ps = fake3b
        matched, unknown, ok = uc._scan_processes(target)
        step(ok is True and [p['pid'] for p in matched] == [999998]
             and unknown == [],
             '兜底 done=true + rows 正常解析并匹配：%r' % (matched,))

        # (d) 新格式 rows 正常解析（防止完成标记改动弄坏有数据的路径）
        fake4 = FakePS(cim=json.dumps({'done': True, 'rows': [{
            'ProcessId': 999997, 'ExecutablePath': want,
            'CommandLine': '"%s" --guard' % want}]}))
        uc.ps = fake4
        matched, unknown, ok = uc._scan_processes(target)
        step(ok is True and [p['pid'] for p in matched] == [999997],
             'done=true + rows 正常解析并精确匹配：%r' % (matched,))
    finally:
        uc.ps = real_ps
        uc.close_panel_windows = real_close
        uc.run = real_run
        uc.time.sleep = real_sleep
        if real_tray is None:
            sys.modules.pop('tray_clean', None)
        else:
            sys.modules['tray_clean'] = real_tray
        shutil.rmtree(target, ignore_errors=True)


def test_cmd_injection_safety():
    print('[3c] 清理脚本注入防护：& | > < ^ ! % 与空格不得变成命令')
    real_dirs = uc._script_dirs
    real_tmp = uc.tempfile
    script_dir = os.path.join(TMP, 'inject_scripts')
    os.makedirs(script_dir, exist_ok=True)
    hit = os.path.join(TMP, 'hit.txt')
    if os.path.exists(hit):
        os.remove(hit)
    mark = os.path.join(TMP, 'second_hit.txt')
    if os.path.exists(mark):
        os.remove(mark)
    # 伪造 /DIR：分号/管道/重定向/百分号/感叹号/脱字符都塞进去
    evil = ('%s\\evil & echo HIT> %s | echo TWO> %s ^!%%PATH%%'
            % (TMP, hit, mark))
    log4 = os.path.join(script_dir, 'injection.log')
    try:
        # (a) 双引号/换行属于不可安全表示字符：直接拒绝，不生成脚本
        for bad in ('C:\\a"b', 'C:\\a\r\nb', 'C:\\a\x00b'):
            try:
                uc._batch_escape(bad)
                ok = False
            except ValueError:
                ok = True
            step(ok, '危险字符 %r 被拒绝（不是静默去掉）' % (bad,))
        uc.tempfile = types.SimpleNamespace(gettempdir=lambda: script_dir)
        step(uc.schedule_cleanup(r'C:\Probe\x"y', LOG, pid=999999,
                                 log_path=log4) is False,
             '含双引号的目标 -> schedule_cleanup 返回 False（按 FAILED 处理）')

        # (b) 含 & | > < ^ ! % 的目标：脚本可以安全生成和执行
        script = uc.cleanup_script(999999, evil, log4)
        import re as _re
        bare = [m for m in _re.finditer(r'%TARGET%', script)
                if not (script[m.start() - 1:m.start()] == '"'
                        and script[m.end():m.end() + 1] == '"')]
        step(not bare, '脚本里所有 %%TARGET%% 展开点都在双引号内（%d 处裸用）'
             % (len(bare),))
        step('DisableDelayedExpansion' in script,
             '延迟展开已关闭，! 不会触发变量展开')
        step('evil & echo HIT' in script and 'PATH' in script,
             '注入文本按字面写进 set/echo，但都包在引号内')

        ok = uc.schedule_cleanup(evil, LOG, pid=999999, log_path=log4)
        step(ok, '含 & | > < ^ ! %% 的目标仍能生成并启动清理脚本')
        bat = os.path.join(script_dir, 'wbox_cleanup_999999.cmd')
        deadline = time.time() + 15
        while os.path.isfile(bat) and time.time() < deadline:
            time.sleep(0.2)
        step(not os.path.isfile(bat), '脚本执行完自删')
        step(not os.path.exists(hit) and not os.path.exists(mark),
             '注入命令没有被执行（未生成 hit.txt/second_hit.txt）')
        with open(log4, encoding='utf-8') as f:
            txt = f.read()
        step('cleanup done' in txt and 'HIT' in txt,
             '成功日志写进指定日志，目标文本按字面记录：%r'
             % txt.strip().replace('\n', ' | '))

        # (c) 合法但带 cmd 特殊字符的真实路径：必须能被正常删除
        legit = os.path.join(TMP, 'legit & safe ^%PATH% !x')
        write(os.path.join(legit, 'sub', 'f.txt'), 'x')
        ok2 = uc.schedule_cleanup(legit, LOG, pid=999999,
                                  log_path=os.path.join(script_dir, 'legit.log'))
        step(ok2, '含 & ^ %% ! 与空格的合法目录成功交棒')
        deadline = time.time() + 20
        while os.path.isdir(legit) and time.time() < deadline:
            time.sleep(0.5)
        step(not os.path.isdir(legit),
             '合法路径（含 & ^ %% ! 空格）经批处理转义后被正确删除')
        with open(os.path.join(script_dir, 'legit.log'), encoding='utf-8') as f:
            txt2 = f.read()
        step('%PATH%' in txt2,
             '%%PATH%% 按字面保留，没有展开成环境变量值：%r' % txt2.strip())
    finally:
        uc._script_dirs = real_dirs
        uc.tempfile = real_tmp
        for p in (hit, mark,
                  os.path.join(script_dir, 'wbox_cleanup_999999.cmd'),
                  evil):
            try:
                if os.path.isdir(p):
                    shutil.rmtree(p, ignore_errors=True)
                elif os.path.isfile(p):
                    os.remove(p)
            except OSError:
                pass


def test_mbcs_unsupported_path():
    print('[3f] 代码页表示不了的路径：不交棒、不记 done、诚实 FAILED/手动删除')
    real_dirs = uc._script_dirs
    script_dir = os.path.join(TMP, 'cp_scripts')
    os.makedirs(script_dir, exist_ok=True)
    logf = os.path.join(script_dir, 'cp.log')
    emoji = os.path.join(TMP, u'wbox_😀_install')
    chinese = os.path.join(TMP, u'wbox_中文_安装')
    fh = None
    try:
        uc._script_dirs = lambda: [script_dir]
        step(uc._mbcs_lossless(u'中文路径') is True,
             '当前代码页可无损表示中文（对照组有效）')
        if uc._mbcs_lossless(u'😀'):
            print('  skip 当前 ANSI 代码页可表示 emoji，无法构造该场景')
            return
        os.makedirs(emoji)
        write(os.path.join(emoji, 'locked.dat'), 'x')
        fh = lock_open(os.path.join(emoji, 'locked.dat'))
        step(uc.schedule_cleanup(emoji, logf, pid=999991,
                                 log_path=logf) is False,
             'emoji 路径 schedule_cleanup 返回 False（不创建可执行脚本）')
        left = [n for n in os.listdir(script_dir)
                if n.startswith('wbox_cleanup_') and n.endswith('.cmd')]
        step(not left, '脚本目录没有留下 .cmd：%r' % (left,))
        with open(logf, encoding='utf-8') as f:
            txt = f.read()
        step('代码页' in txt and ('交棒取消' in txt or '手动删除' in txt),
             '日志写明代码页不支持/交棒取消：%r' % txt.strip())
        step('cleanup done' not in txt, '没有假的 cleanup done')

        info = {}
        state = uc._remove_install_dir(
            emoji, logf, me=os.path.join(emoji, 'WBOX.exe'), info=info)
        step(state == uc.UNINSTALL_FAILED,
             '_remove_install_dir 诚实返回 FAILED（不是 DEFERRED）')
        step(info.get('files_unsupported') is True,
             'info 标记 files_unsupported，结果框据此换说法')
        step(os.path.isdir(emoji), '原目录没有被误删（不会作用到替换后的路径）')
        text, icon = uc.uninstall_message(
            state, emoji, logf, files_unsupported=True)
        step('代码页' in text and emoji in text and logf in text,
             '结果框说明代码页不支持，并给出实际目录与日志路径')
        step('卸载完成' not in text and (icon & 0xF0) == 0x10,
             '结果框不谎称完成，用错误图标')

        write(os.path.join(chinese, 'f.txt'), 'x')
        step(uc.schedule_cleanup(chinese, logf, pid=999992,
                                 log_path=logf) is True,
             '可表示的中文路径仍能正常交棒')
        deadline = time.time() + 20
        while os.path.isdir(chinese) and time.time() < deadline:
            time.sleep(0.3)
        step(not os.path.isdir(chinese), '中文路径被清理脚本真实删除')
        # 脚本里的 echo 由 cmd 按 ANSI 代码页落盘，Python 侧日志是 UTF-8；
        # 同一份日志是混合编码，按字节找 ANSI 原文。
        with open(logf, 'rb') as f:
            raw = f.read()
        step(b'cleanup done: "' + chinese.encode('mbcs') in raw,
             '中文路径的 done 日志按原文记录（ANSI 字节）')
    finally:
        uc._script_dirs = real_dirs
        if fh is not None:
            try:
                fh.close()
            except Exception:
                pass
        for p in (emoji, chinese):
            for root, dirs, files in os.walk(p, topdown=False):
                for n in files:
                    try:
                        os.remove(os.path.join(root, n))
                    except OSError:
                        pass
            shutil.rmtree(p, ignore_errors=True)
        for n in os.listdir(script_dir):
            try:
                os.remove(os.path.join(script_dir, n))
            except OSError:
                pass


def test_schedule_log_propagation():
    print('[3d] 交棒脚本的最终结果必须写回调用方指定的日志')
    real_sched = uc.schedule_cleanup
    got = []
    t = os.path.join(TMP, 'inst_log_prop')
    write(os.path.join(t, 'WBOX.exe'), 'x')
    fh = lock_open(os.path.join(t, 'python38.dll'))
    try:
        def _rec(target, log=None, **kw):
            got.append((target, log, kw))
            return True
        uc.schedule_cleanup = _rec
        st = uc._remove_install_dir(t, LOG, me=os.path.join(t, 'WBOX.exe'))
        step(st == uc.UNINSTALL_DEFERRED,
             '调用 schedule_cleanup 成功后返回 DEFERRED：%r' % (st,))
        step(got and got[0][2].get('log_path') == LOG,
             '调用方 log 路径透传给 schedule_cleanup：%r' % (got,))
    finally:
        fh.close()
        uc.schedule_cleanup = real_sched

    # 真实跑一遍：脚本落在 A 目录，日志写到 B 目录的指定文件
    real_tmp = uc.tempfile
    dir_a = os.path.join(TMP, 'script_dir_a')
    dir_b = os.path.join(TMP, 'log_dir_b')
    os.makedirs(dir_a, exist_ok=True)
    os.makedirs(dir_b, exist_ok=True)
    victim = os.path.join(TMP, 'log_prop_victim')
    write(os.path.join(victim, 'f.txt'), 'x')
    target_log = os.path.join(dir_b, 'caller.log')
    try:
        uc.tempfile = types.SimpleNamespace(gettempdir=lambda: dir_a)
        ok = uc.schedule_cleanup(victim, LOG, pid=999999,
                                 log_path=target_log)
        bat = os.path.join(dir_a, 'wbox_cleanup_999999.cmd')
        step(ok and os.path.isfile(bat),
             '脚本创建在候选目录 A，而不是日志目录 B')
        deadline = time.time() + 20
        while os.path.isdir(victim) and time.time() < deadline:
            time.sleep(0.5)
        step(not os.path.isdir(victim), '脚本仍正常删除目标')
        deadline = time.time() + 5
        while os.path.isfile(bat) and time.time() < deadline:
            time.sleep(0.2)
        with open(target_log, encoding='utf-8') as f:
            txt = f.read()
        step('cleanup done' in txt,
             '最终结果写进调用方指定的 B 目录日志：%r' % txt.strip())
    finally:
        uc.tempfile = real_tmp
        for p in (os.path.join(dir_a, 'wbox_cleanup_999999.cmd'),
                  victim, dir_a, dir_b):
            try:
                if os.path.isdir(p):
                    shutil.rmtree(p, ignore_errors=True)
                elif os.path.isfile(p):
                    os.remove(p)
            except OSError:
                pass


def test_safe_log_path():
    print('[3e] 无可用 TEMP：safe_log_path 返回空而不是抛异常')
    real_dirs = uc._script_dirs
    try:
        uc._script_dirs = lambda: []
        step(uc.safe_log_path() == '',
             '候选目录全空时 safe_log_path 返回空串')
        uc._script_dirs = lambda: [os.path.join(TMP, 'does_not_exist')]
        step(uc.safe_log_path() == '',
             '候选目录都不存在时也不创建、不抛异常')
        uc._script_dirs = lambda: [TMP]
        p = uc.safe_log_path()
        step(os.path.normcase(p) == os.path.normcase(
             os.path.join(TMP, 'wbox_setup.log')),
             '有现成目录时返回该目录下的 wbox_setup.log：%r' % (p,))
    finally:
        uc._script_dirs = real_dirs


class FakeTxn(object):
    def __init__(self):
        self.calls = []

    def recover(self, target=None, log=None, version=''):
        self.calls.append('recover')
        return {'action': '', 'text': ''}

    def begin(self, kind, target, task='', version=''):
        self.calls.append('begin:%s' % kind)
        return {'kind': kind, 'target': target, 'task': task, 'steps': []}

    def step(self, data, name, phase=None, **info):
        self.calls.append('step:%s' % name)

    def finish(self, data):
        self.calls.append('finish')


def call_uninstall(state=None, stop_ok=True, task_ok=True, task_left=False,
                   uninst_left=False):
    """在隔离环境里跑 uninstall()：只碰 TMP，注册表/计划任务全部打桩。"""
    fake = FakeTxn()
    issues = []
    info = {}
    real = dict(
        stop=uc.stop_guard, backup=uc.backup_user_plugins,
        task=uc.delete_task, texists=uc._task_exists,
        key=uc.drop_uninstall_key, kexists=uc._uninstall_key_exists,
        rm=uc._remove_install_dir)
    env = dict(os.environ)
    mod = sys.modules.get('install_txn')
    sys.modules['install_txn'] = fake
    os.environ['ProgramData'] = os.path.join(TMP, 'ProgramData')
    os.environ['USERPROFILE'] = os.path.join(TMP, 'user')
    try:
        uc.stop_guard = lambda target, exe=None: stop_ok
        uc.backup_user_plugins = lambda target, log: ''
        uc.delete_task = lambda task: task_ok
        uc._task_exists = lambda task: task_left
        uc.drop_uninstall_key = lambda: None
        uc._uninstall_key_exists = lambda: uninst_left
        if state is not None:
            uc._remove_install_dir = (
                lambda target, log, me=None, info=None: state)
        target = os.path.join(TMP, 'inst_uninstall')
        write(os.path.join(target, 'WBOX.exe'), 'x')
        with fake_winreg(uninstall_key_present=uninst_left) as fw:
            got = uc.uninstall(target, 'WBOX', LOG, issues, info)
        return got, fake, target, issues, fw, info
    finally:
        uc.stop_guard = real['stop']
        uc.backup_user_plugins = real['backup']
        uc.delete_task = real['task']
        uc._task_exists = real['texists']
        uc.drop_uninstall_key = real['key']
        uc._uninstall_key_exists = real['kexists']
        uc._remove_install_dir = real['rm']
        os.environ.clear()
        os.environ.update(env)
        if mod is None:
            sys.modules.pop('install_txn', None)
        else:
            sys.modules['install_txn'] = mod


def test_uninstall_states():
    print('[4] uninstall()：停不掉 -> FAILED；交棒 -> DEFERRED；残留 -> INCOMPLETE/1')
    got, fake, target, issues, fw, info = call_uninstall(stop_ok=False)
    step(got == uc.UNINSTALL_FAILED, 'stop_guard 失败时 uninstall 返回 FAILED')
    step(os.path.isfile(os.path.join(target, 'WBOX.exe')),
         '停不掉进程时没继续删目录（不会删到一半）')
    step('finish' not in fake.calls and 'begin:uninstall' in fake.calls,
         'FAILED 不把事务标记完成：%r' % (fake.calls,))

    got, fake, target, issues, fw, info = call_uninstall(
        state=uc.UNINSTALL_DEFERRED)
    step(got == uc.UNINSTALL_DEFERRED and info.get('files_deferred') is True,
         '_remove_install_dir 交棒且无系统项 -> DEFERRED，info 标记文件待删')
    step('step:files_deferred' in fake.calls and 'finish' not in fake.calls,
         'DEFERRED 只记阶段、不 finish（下次启动还能 recover）：%r'
         % (fake.calls,))
    step(uc.uninstall_rc(got) == 2, 'DEFERRED 的静默退出码为 2')

    got, fake, target, issues, fw, info = call_uninstall(
        state=uc.UNINSTALL_DONE, uninst_left=False)
    step(got == uc.UNINSTALL_DONE and issues == []
         and info.get('files_deferred') is False,
         '_remove_install_dir 删净且系统项正常 -> DONE，无 issue')
    step('step:files_deleted' in fake.calls and 'finish' in fake.calls,
         'DONE 才写 files_deleted 并收尾事务：%r' % (fake.calls,))
    step(fw.delete_attempts == [uc.LEGACY_KEY],
         '旧 Wingman 注册表键走的是 fake winreg（真实 HKLM 未动）：%r'
         % (fw.delete_attempts,))

    # 计划任务删不掉且确实还在 -> 不能算完成
    got, fake, target, issues, fw, info = call_uninstall(
        state=uc.UNINSTALL_DONE, task_ok=False, task_left=True)
    step(got == uc.UNINSTALL_INCOMPLETE and info.get('files_deferred') is False,
         '计划任务残留时 DONE 升级为 INCOMPLETE（文件已删）：%r' % (got,))
    step(any('计划任务 WBOX' in s for s in issues),
         'issues 里点名未删除的计划任务：%r' % (issues,))
    step('finish' not in fake.calls, 'INCOMPLETE 不收尾事务（保留证据）')
    step(uc.uninstall_rc(got) == 1, 'INCOMPLETE 的静默退出码为 1')

    # 任务本来就不存在（/NOTASK 安装）-> 不算失败
    got2, fake2, _t, issues2, _fw, _info = call_uninstall(
        state=uc.UNINSTALL_DONE, task_ok=False, task_left=False)
    step(got2 == uc.UNINSTALL_DONE and issues2 == [],
         '计划任务原本不存在时不误报 INCOMPLETE：%r/%r' % (got2, issues2))

    # 卸载注册表项仍在 -> INCOMPLETE
    got, fake, target, issues, fw, info = call_uninstall(
        state=uc.UNINSTALL_DONE, uninst_left=True)
    step(got == uc.UNINSTALL_INCOMPLETE and any('注册表' in s for s in issues),
         '卸载注册表项残留时升级为 INCOMPLETE：%r/%r' % (got, issues))

    # 文件交棒 + 系统项失败 -> INCOMPLETE/1（不再保持 DEFERRED/2）
    got, fake, target, issues, fw, info = call_uninstall(
        state=uc.UNINSTALL_DEFERRED, task_ok=False, task_left=True)
    step(got == uc.UNINSTALL_INCOMPLETE and info.get('files_deferred') is True,
         'DEFERRED 与系统项失败并存 -> INCOMPLETE，且标记文件待删：%r/%r'
         % (got, info))
    step(any('计划任务' in s for s in issues) and uc.uninstall_rc(got) == 1,
         '组合场景退出码为 1，issues 不丢：%r/%r' % (got, issues))
    step('step:files_deferred' in fake.calls and 'finish' not in fake.calls,
         '组合场景仍不 finish 事务：%r' % (fake.calls,))


class FakeUser32(object):
    def __init__(self, answer=6):
        self.messages = []
        self.answer = answer

    def MessageBoxW(self, hwnd, text, title, flags):
        self.messages.append((text, title, flags))
        return self.answer


def run_main(state, silent=False, answer=6, hku_ok=True, extra_issues=None,
             log_path=None):
    """uninstall_core.main：全部打桩，只验证文案/退出码。"""
    real = dict(
        ensure=uc.ensure_admin, rt=uc.resolve_target, rk=uc.resolve_task,
        un=uc.uninstall, log=uc.log_line, ctypes=uc.ctypes,
        ua=uc.remove_user_autostart, admin=uc.is_admin,
        safe=uc.safe_log_path)
    fu = FakeUser32(answer)
    seen = []
    try:
        uc.is_admin = lambda: True
        uc.ensure_admin = lambda: True
        uc.resolve_target = lambda args: r'C:\Probe'
        uc.resolve_task = lambda args: 'WBOX'
        if log_path is not None:
            uc.safe_log_path = lambda: log_path

        def _fake_uninstall(target, task, log, issues=None, info=None):
            seen.append(target)
            info['files_deferred'] = (state == uc.UNINSTALL_DEFERRED)
            if extra_issues:
                issues.extend(extra_issues)
            return state

        uc.uninstall = _fake_uninstall
        uc.log_line = lambda msg, path: None
        uc.remove_user_autostart = lambda target, log: hku_ok
        uc.ctypes = types.SimpleNamespace(
            windll=types.SimpleNamespace(user32=fu))
        argv = ['/uninstall'] + (['/S'] if silent else [])
        return uc.main(argv), fu, seen
    finally:
        uc.is_admin = real['admin']
        uc.ensure_admin = real['ensure']
        uc.resolve_target = real['rt']
        uc.resolve_task = real['rk']
        uc.uninstall = real['un']
        uc.log_line = real['log']
        uc.ctypes = real['ctypes']
        uc.remove_user_autostart = real['ua']
        uc.safe_log_path = real['safe']


def test_main_elevation_routing():
    print('[5] main()：未提权 -> 父进程只发起提权（rc=3），绝不自行卸载')
    real = dict(admin=uc.is_admin, ensure=uc.ensure_admin, un=uc.uninstall,
                log=uc.log_line, ctypes=uc.ctypes, rt=uc.resolve_target,
                rk=uc.resolve_task, safe=uc.safe_log_path)
    calls = []
    logs = []
    fu = FakeUser32()
    try:
        uc.log_line = lambda msg, path: logs.append(msg)
        uc.safe_log_path = lambda: ''
        uc.resolve_target = lambda args: r'C:\Probe'
        uc.resolve_task = lambda args: 'WBOX'
        uc.uninstall = lambda *a, **k: calls.append(a) or uc.UNINSTALL_DONE
        uc.ctypes = types.SimpleNamespace(
            windll=types.SimpleNamespace(user32=fu))
        uc.is_admin = lambda: False
        uc.ensure_admin = lambda: True
        rc = uc.main(['/S', '/uninstall'])
        step(rc == uc.RC_ELEVATION_REQUESTED and rc != 0 and calls == []
             and fu.messages == [],
             'runas 拉起成功：rc=3（已请求提权，不是 0=完成）、'
             '未调用 uninstall、无模态框（%r/%r）' % (rc, calls))
        step(any('提权请求已发起' in m for m in logs),
             '交棒日志写明“已发起、结果由子进程负责”：%r' % (logs,))

        uc.ensure_admin = lambda: False
        rc = uc.main(['/S', '/uninstall'])
        step(rc == 1 and calls == [],
             'runas 失败（UAC 取消等）：rc=1、仍不自己卸载（%r）' % (rc,))

        uc.is_admin = lambda: True
        uc.ensure_admin = lambda: False
        rc = uc.main(['/S', '/uninstall'])
        step(rc == 0 and len(calls) == 1,
             '已提权：不调用 ensure_admin，直接执行卸载（%r/%d）'
             % (rc, len(calls)))
    finally:
        uc.is_admin = real['admin']
        uc.ensure_admin = real['ensure']
        uc.uninstall = real['un']
        uc.log_line = real['log']
        uc.ctypes = real['ctypes']
        uc.resolve_target = real['rt']
        uc.resolve_task = real['rk']
        uc.safe_log_path = real['safe']


def test_main_messages():
    print('[6] main() 文案/退出码：DONE=0、DEFERRED=2、FAILED/INCOMPLETE=1')
    rc, fu, seen = run_main(uc.UNINSTALL_DONE)
    step(rc == 0 and '卸载完成' in fu.messages[-1][0],
         'DONE：rc=0、文案「卸载完成」')
    step(bool(fu.messages[-1][2] & 0x40000),
         '结果框带 MB_TOPMOST（不被其它窗口盖住）')
    step(len(seen) == 1 and seen[0] == r'C:\Probe',
         '已经调用卸载，目标路径正确（%r）' % (seen,))

    rc, fu, _ = run_main(uc.UNINSTALL_DEFERRED)
    text = fu.messages[-1][0]
    step(rc == 2 and '卸载完成' not in text,
         'DEFERRED：/S 退出码=2（不是 0），且不说「卸载完成」：%r'
         % text.replace('\n', ' '))
    step('自动删除' in text and r'C:\Probe' in text,
         'DEFERRED：说明目录将在退出后自动删除，并给出路径')
    step((fu.messages[-1][2] & 0xF0) == 0x40,
         'DEFERRED 不是错误/警告图标（还差最后一步）')

    rc, fu, _ = run_main(uc.UNINSTALL_DEFERRED, silent=True)
    step(rc == 2 and fu.messages == [],
         'DEFERRED /S：无模态框、退出码仍为 2')

    rc, fu, _ = run_main(uc.UNINSTALL_FAILED)
    text = fu.messages[-1][0]
    step(rc == 1 and '卸载未完成' in text and 'wbox_setup.log' in text,
         'FAILED：rc=1，说「未完成」并给出日志路径')
    step(bool(fu.messages[-1][2] & 0x10), 'FAILED 用错误图标')
    step('卸载完成' not in text, 'FAILED 文案绝不含「卸载完成」')

    rc, fu, _ = run_main(uc.UNINSTALL_FAILED, silent=True)
    step(rc == 1 and fu.messages == [],
         '/S：不发任何 MessageBox，只用退出码报失败')

    rc, fu, _ = run_main(uc.UNINSTALL_FAILED, log_path='')
    text = fu.messages[-1][0]
    step(rc == 1 and '无可用日志目录' in text,
         '拿不到日志路径时结果框给出可读说明，不裸抛（%r）'
         % text.replace('\n', ' '))

    # 文件删净但系统项没清掉：不能算「卸载完成」
    items = ['计划任务 WBOX 未能删除']
    rc, fu, _ = run_main(uc.UNINSTALL_DONE, extra_issues=items)
    text = fu.messages[-1][0]
    step(rc == 1 and '卸载完成' not in text and '安装目录已删除' in text,
         'INCOMPLETE：文件已删但计划任务残留 -> rc=1、不说「卸载完成」')
    step('计划任务 WBOX 未能删除' in text and (fu.messages[-1][2] & 0xF0) == 0x30,
         'INCOMPLETE：结果框列出未清理的系统项，用警告图标')

    rc, fu, _ = run_main(uc.UNINSTALL_INCOMPLETE, silent=True,
                         extra_issues=items)
    step(rc == 1 and fu.messages == [],
         'INCOMPLETE /S：无模态框，退出码=1')

    # 文件还在等退出后删 + 系统项残留：组合文案不能说「安装目录已删除」
    rc, fu, _ = run_main(uc.UNINSTALL_DEFERRED, extra_issues=items)
    text = fu.messages[-1][0]
    step(rc == 1 and '安装目录已删除' not in text and '仍有文件' in text,
         'DEFERRED+issues 升级 INCOMPLETE/1，且不说「安装目录已删除」')
    step(items[0] in text and (fu.messages[-1][2] & 0xF0) == 0x30,
         '组合场景列出系统项并用警告图标')

    rc, fu, _ = run_main(uc.UNINSTALL_DEFERRED, silent=True,
                         extra_issues=items)
    step(rc == 1 and fu.messages == [],
         'DEFERRED+issues /S：退出码=1、无模态框')

    # 文件删净、但某用户的开机自启没确认清掉
    rc, fu, _ = run_main(uc.UNINSTALL_DONE, hku_ok=False)
    text = fu.messages[-1][0]
    step(rc == 1 and '开机自启' in text and '卸载完成' not in text,
         'HKU 自启未清干净：升级为 INCOMPLETE、rc=1、点名开机自启')
    step('已加载用户' in text, 'HKU 残留文案限定「已加载用户」，不承诺所有用户')

    rc, fu, _ = run_main(uc.UNINSTALL_DONE, silent=True, hku_ok=False)
    step(rc == 1, 'INCOMPLETE /S（HKU 失败）：退出码=1')

    # 文件交棒 + HKU 失败：仍是 INCOMPLETE/1，文案保持“文件待删”
    rc, fu, _ = run_main(uc.UNINSTALL_DEFERRED, hku_ok=False)
    text = fu.messages[-1][0]
    step(rc == 1 and '仍有文件' in text and '开机自启' in text
         and '安装目录已删除' not in text,
         'DEFERRED+HKU 失败：INCOMPLETE/1、文件待删文案不变形')

    rc, fu, _ = run_main(uc.UNINSTALL_FAILED, answer=7)
    step(rc == 0 and len(fu.messages) == 1,
         '确认框选「否」：不开始卸载、不弹「未完成」结果框（%r）'
         % ([m[0][:12] for m in fu.messages],))


def run_setup_uninstall(state, silent=False, hku_ok=True, extra_issues=None):
    """setup_abg 的 /UNINSTALL 分支：验证它不再对残留说「卸载完成」。"""
    real = dict(
        admin=setup_abg.is_admin, un=setup_abg.uninstall,
        log=setup_abg.log_line, ctypes=setup_abg.ctypes,
        relaunch=setup_abg._relaunch_from_temp,
        rt=setup_abg.resolve_target, rk=setup_abg.resolve_task,
        ua=uc.remove_user_autostart, argv=sys.argv)
    fu = FakeUser32()
    try:
        setup_abg.is_admin = lambda: True
        setup_abg._relaunch_from_temp = (
            lambda target, task, silent=False: None)
        setup_abg.resolve_target = lambda args: r'C:\Probe'
        setup_abg.resolve_task = lambda args: 'WBOX'

        def _fake_uninstall(target, task, log, issues=None, info=None):
            info['files_deferred'] = (state == uc.UNINSTALL_DEFERRED)
            if extra_issues:
                issues.extend(extra_issues)
            return state

        setup_abg.uninstall = _fake_uninstall
        setup_abg.log_line = lambda msg, path: None
        setup_abg.ctypes = types.SimpleNamespace(
            windll=types.SimpleNamespace(user32=fu))
        uc.remove_user_autostart = lambda target, log: hku_ok
        sys.argv = ['Setup_WBOX.exe', '/UNINSTALL', '/FROMTEMP'] + (
            ['/S'] if silent else [])
        return setup_abg.main(), fu
    finally:
        setup_abg.is_admin = real['admin']
        setup_abg.uninstall = real['un']
        setup_abg.log_line = real['log']
        setup_abg.ctypes = real['ctypes']
        setup_abg._relaunch_from_temp = real['relaunch']
        setup_abg.resolve_target = real['rt']
        setup_abg.resolve_task = real['rk']
        uc.remove_user_autostart = real['ua']
        sys.argv = real['argv']


def test_setup_branch():
    print('[7] Setup GUI 卸载分支：按结果状态说话（GUI 验收的同一段代码）')
    rc, fu = run_setup_uninstall(uc.UNINSTALL_DONE)
    step(rc == 0 and '卸载完成' in fu.messages[-1][0],
         'Setup DONE：rc=0、「卸载完成」')

    rc, fu = run_setup_uninstall(uc.UNINSTALL_DEFERRED)
    text = fu.messages[-1][0]
    step(rc == 2 and '卸载完成' not in text and '自动删除' in text,
         'Setup DEFERRED：rc=2、不说「卸载完成」，说明会自删：%r'
         % text.replace('\n', ' '))

    rc, fu = run_setup_uninstall(uc.UNINSTALL_DEFERRED, silent=True)
    step(rc == 2 and fu.messages == [],
         'Setup DEFERRED /S：无模态框、rc=2')

    rc, fu = run_setup_uninstall(uc.UNINSTALL_FAILED)
    text = fu.messages[-1][0]
    step(rc == 1 and '卸载未完成' in text and 'wbox_setup.log' in text,
         'Setup FAILED：rc=1、说「未完成」并给日志路径')

    rc, fu = run_setup_uninstall(uc.UNINSTALL_FAILED, silent=True)
    step(rc == 1 and fu.messages == [], 'Setup /S：无模态框，rc=1')

    rc, fu = run_setup_uninstall(uc.UNINSTALL_DONE, hku_ok=False)
    text = fu.messages[-1][0]
    step(rc == 1 and '开机自启' in text and '卸载完成' not in text,
         'Setup：HKU 自启没清干净 -> INCOMPLETE、rc=1、不说「卸载完成」')

    rc, fu = run_setup_uninstall(uc.UNINSTALL_DONE,
                                 extra_issues=['卸载注册表项未能删除'])
    text = fu.messages[-1][0]
    step(rc == 1 and '卸载注册表项未能删除' in text
         and '安装目录已删除' in text,
         'Setup：系统项残留写进结果框、按未完成返回')

    # 文件待退出后删 + 系统项残留：不能沿用「安装目录已删除」文案
    rc, fu = run_setup_uninstall(uc.UNINSTALL_DEFERRED,
                                 extra_issues=['计划任务 WBOX 未能删除'])
    text = fu.messages[-1][0]
    step(rc == 1 and '仍有文件' in text
         and '安装目录已删除' not in text,
         'Setup：DEFERRED+issues -> INCOMPLETE/1，文案不谎称已删除')


def run_setup_elevation(argv, ensure=True):
    """Setup 入口非提权分支：只发起提权时不能返回 0=完成。"""
    real = dict(
        admin=setup_abg.is_admin, ensure=setup_abg.ensure_admin,
        rt=setup_abg.resolve_target, rk=setup_abg.resolve_task,
        safe=uc.safe_log_path, argv=sys.argv,
        has_print=hasattr(setup_abg, 'print'),
        pr=getattr(setup_abg, 'print', None))
    printed = []
    try:
        setup_abg.is_admin = lambda: False
        setup_abg.ensure_admin = lambda: ensure
        setup_abg.resolve_target = lambda args: r'C:\Probe'
        setup_abg.resolve_task = lambda args: 'WBOX'
        uc.safe_log_path = lambda: ''
        setup_abg.print = lambda *a, **k: printed.append(a)
        sys.argv = ['Setup_WBOX.exe'] + argv
        return setup_abg.main(), printed
    finally:
        setup_abg.is_admin = real['admin']
        setup_abg.ensure_admin = real['ensure']
        setup_abg.resolve_target = real['rt']
        setup_abg.resolve_task = real['rk']
        uc.safe_log_path = real['safe']
        sys.argv = real['argv']
        if real['has_print']:
            setup_abg.print = real['pr']
        else:
            try:
                del setup_abg.print
            except AttributeError:
                pass


def test_setup_elevation_routing():
    print('[7a] Setup 入口非提权：卸载只报「已请求提权」(3)，不报 0=完成')
    rc, _ = run_setup_elevation(['/UNINSTALL', '/S'])
    step(rc == uc.RC_ELEVATION_REQUESTED and rc != 0,
         'Setup /uninstall /S 提权成功：rc=3（结果未回传），不是 0')
    rc, _ = run_setup_elevation(['/UNINSTALL'])
    step(rc == uc.RC_ELEVATION_REQUESTED,
         'Setup /uninstall（交互）提权成功同样 rc=3，结果框由提权副本负责')
    rc, printed = run_setup_elevation(['/UNINSTALL', '/S'], ensure=False)
    step(rc == 1 and printed,
         'UAC 被拒：rc=1 并给出可读提示，不静默成功')
    rc, _ = run_setup_elevation(['/S'])
    step(rc == 0, '安装路径不受影响：提权成功后仍按 0 返回')


def test_relaunch_preserves_silent():
    print('[7b] Setup 自我搬迁：交互/静默意图原样传给副本')
    real = dict(
        frozen=getattr(sys, 'frozen', None), exe=sys.executable,
        tmp=setup_abg.tempfile, spawn=setup_abg._spawn,
        log=setup_abg.log_line)
    target = os.path.join(TMP, 'relaunch_target')
    write(os.path.join(target, 'Setup_WBOX.exe'), 'x')
    calls = []
    try:
        setup_abg.tempfile = types.SimpleNamespace(gettempdir=lambda: TMP)
        setup_abg._spawn = lambda argv: (calls.append(list(argv)) or True)
        setup_abg.log_line = lambda msg, path: None
        sys.frozen = True
        sys.executable = os.path.join(target, 'Setup_WBOX.exe')

        step(setup_abg._relaunch_from_temp(target, 'WBOX', False) == 0,
             '交互式卸载搬迁成功（父进程 0 退出，结果框交给副本）')
        step('/S' not in calls[-1] and '/FROMTEMP=1' in calls[-1],
             '交互式副本不带 /S，保留结果框：%r' % (calls[-1],))

        rc = setup_abg._relaunch_from_temp(target, 'WBOX', True)
        step(rc == uc.RC_ELEVATION_REQUESTED and rc != 0,
             '静默卸载交棒后返回 3（已发起），绝不返回 0=完成：%r' % (rc,))
        step('/S' in calls[-1],
             '静默卸载仍以 /S 启动副本：%r' % (calls[-1],))

        setup_abg._spawn = lambda argv: False
        step(setup_abg._relaunch_from_temp(target, 'WBOX', True) is None,
             '副本启动失败 -> None，调用方就地继续（不谎报送出）')
    finally:
        if real['frozen'] is None:
            try:
                del sys.frozen
            except AttributeError:
                pass
        else:
            sys.frozen = real['frozen']
        sys.executable = real['exe']
        setup_abg.tempfile = real['tmp']
        setup_abg._spawn = real['spawn']
        setup_abg.log_line = real['log']
        for p in (os.path.join(TMP, 'abg_uninstall.exe'), target):
            try:
                if os.path.isdir(p):
                    shutil.rmtree(p, ignore_errors=True)
                elif os.path.isfile(p):
                    os.remove(p)
            except OSError:
                pass


def test_elevate_params():
    print('[5b] 提权参数：空格/引号/尾部反斜杠按 CommandLineToArgvW 还原')
    args = ['/uninstall', '/S', '/DIR=C:\\Program Files\\WBOX\\',
            '/TASK=WBOX', '/X=a"b']
    params = uc.elevate_params(args)
    shell32 = ctypes.windll.shell32
    shell32.CommandLineToArgvW.restype = ctypes.POINTER(ctypes.c_wchar_p)
    argc = ctypes.c_int(0)
    argv = shell32.CommandLineToArgvW(params, ctypes.byref(argc))
    try:
        parsed = [argv[i] for i in range(argc.value)]
    finally:
        ctypes.windll.kernel32.LocalFree(argv)
    step(parsed == args,
         '参数经 ShellExecute 解析后逐项一致（尾部反斜杠不吞引号）：%r'
         % (parsed,))
    step(uc.elevate_params([]) == '', '无参数时返回空串（ShellExecute 传 None）')


def test_setup_handoff_matrix():
    print('[7c] Setup 交棒矩阵：目录内 /S=3、交互=0；目录外直接执行真实码')
    real = dict(
        frozen=getattr(sys, 'frozen', None), exe=sys.executable,
        spawn=setup_abg._spawn, admin=setup_abg.is_admin,
        un=setup_abg.uninstall, ua=uc.remove_user_autostart,
        rt=setup_abg.resolve_target, rk=setup_abg.resolve_task,
        safe=uc.safe_log_path, argv=sys.argv, tmp=setup_abg.tempfile)
    inside = os.path.join(TMP, 'handoff_target')
    outside = os.path.join(TMP, 'handoff_other')
    os.makedirs(inside, exist_ok=True)
    os.makedirs(outside, exist_ok=True)
    write(os.path.join(inside, 'Setup_WBOX.exe'), 'x')
    calls = []
    executed = []
    try:
        setup_abg.tempfile = types.SimpleNamespace(gettempdir=lambda: TMP)
        setup_abg._spawn = lambda argv: (calls.append(list(argv)) or True)
        setup_abg.is_admin = lambda: True
        setup_abg.resolve_target = lambda a: inside
        setup_abg.resolve_task = lambda a: 'WBOX'
        uc.safe_log_path = lambda: ''
        uc.remove_user_autostart = lambda target, log: True

        def _must_not_run(*a, **k):
            executed.append('inside')
            return uc.UNINSTALL_DONE
        setup_abg.uninstall = _must_not_run
        sys.frozen = True
        sys.executable = os.path.join(inside, 'Setup_WBOX.exe')

        sys.argv = ['Setup_WBOX.exe', '/UNINSTALL', '/S']
        rc = setup_abg.main()
        step(rc == uc.RC_ELEVATION_REQUESTED and calls and not executed,
             '目录内 /S：返回 3（已交棒），父进程没有就地卸载')

        sys.argv = ['Setup_WBOX.exe', '/UNINSTALL']
        rc = setup_abg.main()
        step(rc == 0 and not executed,
             '目录内交互式：返回 0，结果框由副本负责（既有行为）')

        # 从 ISO / %TEMP% 等安装目录外运行：不交棒，直接执行并返回真实码。
        # 这解释了 VM 里 Start-Process -Wait 得到 SETUPRC=0：命中该分支，
        # 0 表示卸载真的完成，不是“交棒成功”。
        sys.executable = os.path.join(outside, 'Setup_WBOX.exe')
        done = []

        def _inline(target, task, log, issues=None, info=None):
            done.append(True)
            info['files_deferred'] = False
            return uc.UNINSTALL_DONE
        setup_abg.uninstall = _inline
        sys.argv = ['Setup_WBOX.exe', '/UNINSTALL', '/S']
        rc = setup_abg.main()
        step(rc == 0 and done,
             '目录外 /S：不交棒，直接卸载并返回真实 DONE=0（VM 口径）')

        done[:] = []

        def _inline_deferred(target, task, log, issues=None, info=None):
            done.append(True)
            info['files_deferred'] = True
            return uc.UNINSTALL_DEFERRED
        setup_abg.uninstall = _inline_deferred
        rc = setup_abg.main()
        step(rc == 2 and done,
             '目录外 /S：真实 DEFERRED 返回 2，不冒充交棒 3')
    finally:
        if real['frozen'] is None:
            try:
                del sys.frozen
            except AttributeError:
                pass
        else:
            sys.frozen = real['frozen']
        sys.executable = real['exe']
        setup_abg._spawn = real['spawn']
        setup_abg.is_admin = real['admin']
        setup_abg.uninstall = real['un']
        uc.remove_user_autostart = real['ua']
        setup_abg.resolve_target = real['rt']
        setup_abg.resolve_task = real['rk']
        uc.safe_log_path = real['safe']
        sys.argv = real['argv']
        setup_abg.tempfile = real['tmp']
        for p in (inside, outside, os.path.join(TMP, 'abg_uninstall.exe')):
            shutil.rmtree(p, ignore_errors=True)


class WriterOnly(object):
    """只有 write()、不可调用——和修复前的 _GuiLog 一样。"""

    def __init__(self):
        self.lines = []

    def write(self, msg):
        self.lines.append(msg)


def test_log_line_sink():
    print('[8] log_line：有 write() 的 sink 不再 TypeError（GUI 安装第一行日志）')
    w = WriterOnly()
    try:
        uc.log_line('hello sink', w)
        ok = len(w.lines) == 1 and 'hello sink' in w.lines[0]
        err = None
    except BaseException as e:
        ok, err = False, repr(e)
    step(ok, 'writer-only 对象收到日志（%r）'
         % (w.lines if ok else err,))

    got = []
    uc.log_line('cb', lambda m: got.append(m))
    step(len(got) == 1 and 'cb' in got[0], 'callable 回调照旧可用')

    p = os.path.join(TMP, 'logline.txt')
    uc.log_line('to file', p)
    with open(p, encoding='utf-8') as f:
        step('to file' in f.read(), '字符串路径照旧追加写文件')

    try:
        uc.log_line('bad', 12345)          # 既不是路径也不是 sink
        ok2 = True
    except BaseException as e:
        ok2, err = False, repr(e)
    step(ok2, '日志参数不可写时吞掉异常，不反过来弄挂安装（%r）'
         % (err if not ok2 else 'no raise',))

    # GUI 安装器真正的 sink
    seen = []
    glog = setup_abg._GuiLog(seen.append, os.path.join(TMP, 'gui.log'))
    try:
        uc.log_line('gui line', glog)
        glog('via call')
        ok3 = any('gui line' in s for s in seen) and any(
            'via call' in s for s in seen)
        err = None
    except BaseException as e2:
        ok3, err = False, repr(e2)
    step(ok3, 'setup_abg._GuiLog 既能被 log_line 写、也能当回调（%r）'
         % (err or 'ok',))
    with open(os.path.join(TMP, 'gui.log'), encoding='utf-8') as f:
        t = f.read()
    step('gui line' in t and 'via call' in t,
         '_GuiLog 同时落到文件，供「查看详情」展开')


def main():
    try:
        test_target_processes()
        test_stop_guard()
        test_scan_untrusted_empty()
        test_remove_install_dir()
        test_cleanup_script()
        test_temp_robustness()
        test_cleanup_creation_fallback()
        test_cmd_injection_safety()
        test_mbcs_unsupported_path()
        test_schedule_log_propagation()
        test_safe_log_path()
        test_uninstall_states()
        test_main_elevation_routing()
        test_elevate_params()
        test_main_messages()
        test_setup_branch()
        test_setup_elevation_routing()
        test_relaunch_preserves_silent()
        test_setup_handoff_matrix()
        test_log_line_sink()
    finally:
        shutil.rmtree(TMP, ignore_errors=True)

    print('\nPASS %d / FAIL %d' % (len(PASSED), len(FAILED)))
    if FAILED:
        for m in FAILED:
            print('  - ' + m)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
