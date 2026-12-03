# -*- coding: utf-8 -*-
"""卸载与安装共用的系统动作（单一来源，纯标准库）。

v2.6.0 从 installer/setup_abg.py 抽出：卸载入口并进主 exe
（WBOX.exe /uninstall），不再往安装目录放 Uninstall_Wingman.exe
全量副本（旧做法是 Setup 自拷贝，+5.81 MB）。setup_abg 与 abg_main
都 import 本模块，卸载逻辑只此一份。

只依赖标准库：守护 exe 与 Setup 都要冻结它，绝不能拖 tkinter / wmi /
uuid 这类包（见 L2 铁律 6）。winreg 一律函数内惰性 import。
"""
import ctypes
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

import runtime_mode
from core_defaults import VERSION

APP_EXE = 'WBOX.exe'
DEFAULT_TASK = 'WBOX'
UNINST_KEY = r'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\WBOX'
DEFAULT_DIR = r'C:\Program Files\WBOX'
# v2.19.0 普通用户模式的开机自启值；卸载必须清掉，否则重启会尝试拉起
# 已被删除的 exe（Run 值残留成僵尸项）。卸载通常是**提权进程**，HKCU 指向
# 的是提权账户；真正写过自启的普通用户配置在 HKU\<SID> 下，所以按 SID 枚举。
RUN_KEY = r'Software\Microsoft\Windows\CurrentVersion\Run'
RUN_VALUE = 'WBOX'
# 没有交互桌面/自启语义的系统账户：不清理、也不因拒绝访问报「未确认」。
SYSTEM_SIDS = ('S-1-5-18', 'S-1-5-19', 'S-1-5-20')

# v2.11.0 全量改名前的旧标识：只用于安装器迁移与卸载清残留，不再新建。
LEGACY_EXE = 'Wingman.exe'
LEGACY_TASK = 'Wingman'
LEGACY_KEY = r'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Wingman'
LEGACY_DIR = r'C:\Program Files\Wingman'

# 安装包自带的内置插件（plugins\<id>\）。这个名单只用来区分"我们要覆盖的"
# 与"用户自己装的"：不在名单里的插件目录在升级/卸载时必须保住。
#
# v2.11.3 起本体不再附带插件（插件在独立的 wbox-plugins 仓库分发），所以这里
# 是**空集**：安装器不再覆盖任何插件目录，升级 / 卸载时所有插件都按"用户的"
# 对待 —— 暂存后原样还原、卸载时整份备份。名单保留是接口兼容，不是遗留。
BUILTIN_PLUGINS = ()

# 安装器是提权运行的：外部命令一律用 SystemRoot\System32 下的绝对路径，
# 避免 PATH / 当前目录里的同名 exe 被优先执行。
SYS32 = os.path.join(os.environ.get('SystemRoot', r'C:\Windows'), 'System32')
TASKLIST = os.path.join(SYS32, 'tasklist.exe')
TASKKILL = os.path.join(SYS32, 'taskkill.exe')
SCHTASKS = os.path.join(SYS32, 'schtasks.exe')
POWERSHELL = os.path.join(SYS32, 'WindowsPowerShell', 'v1.0', 'powershell.exe')
CMD = os.path.join(SYS32, 'cmd.exe')

# resolve_target 的解析来源：'/DIR' / '已安装记录（/DIR 为空）' / '默认目录（/DIR 为空）'。
# 安装开头会把它打进日志，出问题时能一眼看出是参数没传进来还是参数空了。
TARGET_SOURCE = '默认目录'


# ---------------- 基础 ----------------
def is_admin():
    try:
        return bool(ctypes.windll.shell32.IsUserAnAdmin())
    except Exception:
        return False


def elevate_params(argv):
    """把 argv 还原成 ShellExecuteW 可用的参数字符串。

    旧实现 `'"%s"' % a` 对以反斜杠结尾的参数（如 `/DIR=C:\\WBOX\\`）会
    产出 `"...WBOX\"`：Windows 命令行解析会把 `\\"` 当转义引号，参数被
    拼错，提权子进程可能收不到 `/uninstall`（VM 复验“子进程没日志、目标
    没删”的一个可解释路径）。subprocess.list2cmdline 与
    CommandLineToArgvW 的解析规则互逆，能正确处理空格、引号和尾部反斜杠。
    """
    args = [str(a) for a in argv]
    if not args:
        return ''
    try:
        return subprocess.list2cmdline(args)
    except Exception:
        return ' '.join('"%s"' % a.replace('"', '\\"') for a in args)


def ensure_admin():
    """没有管理员权限就自我提权重开。"""
    if is_admin():
        return True
    try:
        params = elevate_params(sys.argv[1:])
        rc = ctypes.windll.shell32.ShellExecuteW(
            None, 'runas', sys.executable, params or None, None, 1)
        return rc and rc > 32
    except Exception:
        return False


def run(args, timeout=120, check=False):
    try:
        p = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                           creationflags=0x08000000, timeout=timeout)
        out = (p.stdout or b'').decode('mbcs', 'replace').strip()
        return p.returncode, out
    except Exception as e:
        return -1, repr(e)


def ps(script, timeout=60):
    return run([POWERSHELL, '-NoProfile', '-NonInteractive', '-Command', script],
               timeout=timeout)


def log_line(msg, path):
    line = '%s %s' % (time.strftime('%Y-%m-%d %H:%M:%S'), msg)
    try:
        print(line)
    except Exception:
        # 控制台代码页表示不了（emoji 安装路径等）时不能反过来弄挂卸载；
        # 文件日志仍是 UTF-8，原文不受影响。
        try:
            print(line.encode('ascii', 'backslashreplace').decode('ascii'))
        except Exception:
            pass
    # 静默安装传文件路径；GUI 传内存 sink（_GuiLog，供「查看详情」）。
    # v2.19.0 回归修复：sink 是「有 write() 的对象」，不一定是 callable。
    # 以前只在 callable 分支里认 write，_GuiLog 不 callable 就一路走到
    # open(sink) -> TypeError（"expected str ... not _GuiLog"），GUI 安装
    # 在第一行日志就失败；静默安装因为传的是路径所以看不出来。
    sink = getattr(path, 'write', None)
    if callable(sink):
        try:
            sink(line)
        except Exception:
            pass
        return
    if callable(path):
        try:
            path(line)
        except Exception:
            pass
        return
    try:
        with open(path, 'a', encoding='utf-8') as f:
            f.write(line + '\n')
    except (OSError, TypeError, ValueError):
        # 日志绝不能反过来把安装/卸载弄挂：传了既不可写也不是路径的东西时吞掉。
        pass


def flag(args, key, default=False):
    """把 /AUTO=0、/AUTO=true 这类参数解析成布尔（字符串 "0" 不能当真值）。"""
    v = args.get(key)
    if v is None:
        return default
    if v is True:
        return True
    return str(v).strip().lower() in ('1', 'true', 'yes', 'on')


# ---------------- 目标判定 ----------------
def arg_map(argv):
    out = {}
    for a in argv:
        if a.startswith('/') or a.startswith('-'):
            body = a[1:]
            if '=' in body:
                k, v = body.split('=', 1)
                out[k.upper()] = v
            else:
                out[body.upper()] = True
    return out


def installed_dir():
    try:
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, UNINST_KEY) as k:
            return winreg.QueryValueEx(k, 'InstallLocation')[0]
    except Exception:
        pass
    # v2.11.0 迁移：新键还没有时读旧 Wingman 键；旧默认目录映射到新默认目录，
    # 自定义目录尊重用户当初的选择（标识仍换 exe/任务/键，目录名不动）。
    try:
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, LEGACY_KEY) as k:
            old = winreg.QueryValueEx(k, 'InstallLocation')[0]
        if os.path.normcase(old) == os.path.normcase(LEGACY_DIR):
            return DEFAULT_DIR
        return old
    except Exception:
        return ''


def resolve_target(args):
    """解析安装目录。

    /DIR 的值可能带引号（/DIR="C:\\Program Files\\ABG"），也可能为空（/DIR=）。
    处理规则：先去掉首尾的引号与空白；空值回落到"已安装记录 → 默认目录"，
    最后统一 normpath，保证日志与后续 os.makedirs 用的是同一个规范路径。
    """
    global TARGET_SOURCE
    raw = args.get('DIR')
    d = raw if isinstance(raw, str) else ''
    # 引号可能出现在任意一侧（/DIR="C:\A"、/DIR='C:\A'、/DIR=C:\A"）
    for _ in range(3):
        before = d
        d = d.strip().strip('"').strip("'").strip()
        if d == before:
            break
        if not d:
            break
    if d:
        TARGET_SOURCE = '/DIR'
    else:
        inst = installed_dir()
        if inst:
            d, TARGET_SOURCE = inst, '已安装记录（/DIR 为空）'
        else:
            d, TARGET_SOURCE = DEFAULT_DIR, '默认目录（/DIR 为空）'
        print('/DIR 未指定或为空，回落到%s：%s' % (TARGET_SOURCE, d))
    d = os.path.normpath(d)
    return d


def resolve_task(args):
    t = args.get('TASK')
    return t if isinstance(t, str) and t else DEFAULT_TASK


# ---------------- 系统动作 ----------------
def _norm_path(path):
    try:
        return os.path.normcase(os.path.abspath(str(path)))
    except Exception:
        return ''


def _scan_processes(target, exe=None, timeout=6):
    """枚举同名进程并分成「可证明属于本安装」与「无法确认」两类。

    返回 (matched, unknown, ok)：
    - matched：映像路径与 target\\exe 完全相等，命令行可读时 argv[0] 也
      指向同一文件（可安全 taskkill）。
    - unknown：映像名命中但 ExecutablePath 读不出来（VM 实测 PID 1720
      Path 为空）。这类进程**既不能杀，也不能当成本安装守护**，只用于
      诊断输出。
    - ok=False：枚举本身失败（WMI 与 Get-Process 都不可用/超时）。此时
      空列表不代表"没有目标进程"，调用方不能据此说已停止。
    - ok=True 只在枚举结果可信时成立：CIM 用 try/catch 包住并在错误时以
      非零退出码结束，成功时输出 `{"done":true,"rows":[...]}`；或 Get-Process
      兜底同样带完成标记成功。CIM rc=0 的 `[]`（没有 done 标记）不能单独
      证明枚举完成——WMI 错误会被 SilentlyContinue 吞掉——必须再兜底确认。

    timeout 收紧到 8s：VM 上 WMI 卡死时旧实现 30s×2 会把 stop_guard 拖到
    60s 以上，且最后仍误报「仍有进程占用」。
    """
    name = exe or APP_EXE
    proc = os.path.splitext(name)[0]
    want = _norm_path(os.path.join(target, name))
    if not want:
        return [], [], False
    # 明确完成标记：仅当 Get-CimInstance 整个枚举无异常跑完才输出 done。
    # 旧实现用 SilentlyContinue + ConvertTo-Json：WMI 被策略拦/服务异常时
    # 会得到 rc=0 与空输出（或 `[]`），与「真的零匹配」无法区分。现在
    # 异常走 catch -> exit 3，rc 与输出都能证明枚举是否完成。
    filt = ("$ErrorActionPreference='Stop';"
            "try {"
            "$r=@(Get-CimInstance Win32_Process -Filter \"Name='%s.exe'\" | "
            "Select-Object ProcessId,ExecutablePath,CommandLine);"
            "[pscustomobject]@{done=$true; rows=$r} | "
            "ConvertTo-Json -Compress -Depth 4"
            "} catch {"
            "[Console]::Error.WriteLine($_.Exception.Message); exit 3"
            "}") % proc.replace("'", "''")
    rc, out = ps(filt, timeout=timeout)
    rows = []
    cim_done = False
    if rc == 0:
        text = (out or '').strip()
        data = None
        if text:
            try:
                data = json.loads(text)
            except ValueError:
                data = None
        if isinstance(data, dict) and data.get('done') is True:
            # 新格式：done=true 证明枚举完整（rows 为空就是真的零匹配）。
            cim_done = True
            payload = data.get('rows')
            if isinstance(payload, dict):
                payload = [payload]
            if not isinstance(payload, list):
                payload = []
            for it in payload:
                if not isinstance(it, dict):
                    continue
                if it.get('ProcessId') is None and it.get('pid') is None:
                    continue
                path = it.get('ExecutablePath') or it.get('path') or ''
                cmd = it.get('CommandLine') or it.get('cmdline') or ''
                rows.append((it.get('ProcessId') or it.get('pid'), path, cmd))
        elif isinstance(data, list):
            # 兼容旧格式/测试桩：只有拿到具体行才算有数据；空数组 `[]`
            # 不能当“枚举完成”（可能正是被吞掉的 WMI 错误）。
            for it in data:
                if not isinstance(it, dict):
                    continue
                if it.get('ProcessId') is None and it.get('pid') is None:
                    continue
                path = it.get('ExecutablePath') or it.get('path') or ''
                cmd = it.get('CommandLine') or it.get('cmdline') or ''
                rows.append((it.get('ProcessId') or it.get('pid'), path, cmd))
        elif isinstance(data, dict):
            # 旧格式单结果（ConvertTo-Json 对 1 个对象输出 dict）；完成
            # 标记由上面的 done=true 分支处理，这里只认真正的进程行。
            if data.get('ProcessId') is not None or data.get('pid') is not None:
                path = data.get('ExecutablePath') or data.get('path') or ''
                cmd = data.get('CommandLine') or data.get('cmdline') or ''
                rows.append((data.get('ProcessId') or data.get('pid'),
                             path, cmd))
    ok = bool(cim_done or rows)
    # 结果为空且 CIM 不能证明枚举完成时，不能断定"没有目标进程"：再用
    # Get-Process 按完整路径确认一次。兜底成功才把 ok 置为可信——旧实现
    # 在 CIM rc=0 时就置 ok=True，兜底失败也不回退，stop_guard 因此把
    # 「查不清」当成「已停止」，继续删任务/注册表。
    if not ok:
        # CIM 不可用（WMI 被安全策略拦等）时退回 Get-Process：仍按完整
        # 映像路径精确比较，只是拿不到命令行，不做命令行的二次校验。
        # 同样用 done 标记 + 异常非零退出，避免 SilentlyContinue 把
        # Get-Process 的错误吞成“空枚举也成功”。但“找不到同名进程”本身
        # 是合法零匹配：只把 ObjectNotFound 当零匹配，其它错误才 exit 3。
        q = target.replace("'", "''")
        rc2, out2 = ps(
            "$ErrorActionPreference='Stop';"
            "$ev=@();"
            "$r=@(Get-Process %s -ErrorAction SilentlyContinue "
            "-ErrorVariable +ev | Where-Object { $_.Path -and "
            "($_.Path -ieq '%s\\%s') } | ForEach-Object { "
            "\"$($_.Id)|$($_.Path)\" });"
            "$bad=@($ev | Where-Object { "
            "$_.CategoryInfo.Category -ne 'ObjectNotFound' });"
            "if ($bad.Count -gt 0) { "
            "[Console]::Error.WriteLine($bad[0].Exception.Message); exit 3 };"
            "[pscustomobject]@{done=$true; rows=$r} | "
            "ConvertTo-Json -Compress -Depth 3"
            % (proc, q, name), timeout=max(3, timeout // 2))
        if rc2 == 0:
            text2 = (out2 or '').strip()
            data2 = None
            if text2:
                try:
                    data2 = json.loads(text2)
                except ValueError:
                    data2 = None
            if isinstance(data2, dict) and data2.get('done') is True:
                ok = True
                payload = data2.get('rows')
                if isinstance(payload, str):
                    payload = [payload]
                if not isinstance(payload, list):
                    payload = []
                for line in payload:
                    if not isinstance(line, str):
                        continue
                    pid_s, sep, path = line.partition('|')
                    if sep and pid_s.strip().isdigit():
                        rows.append((int(pid_s.strip()), path, ''))
            elif not text2:
                # rc=0 却没有任何输出：无法区分“真的零匹配”和脚本/宿主
                # 异常没输出。只有 done=true 的 JSON 才能证明枚举完整，
                # 空输出一律按不可信处理（ok 保持 False）。
                ok = False
            elif isinstance(data2, list) or text2.startswith('{'):
                # 输出有内容却既不是 done 标记也不是干净的行列表：不可信。
                ok = False
            else:
                # 旧格式逐行 "pid|path"（测试桩）；至少一行合法才可信。
                parsed = []
                for line in text2.splitlines():
                    pid_s, sep, path = line.partition('|')
                    if sep and pid_s.strip().isdigit():
                        parsed.append((int(pid_s.strip()), path, ''))
                if parsed:
                    ok = True
                    rows.extend(parsed)
    matched, unknown = [], []
    for pid, path, cmd in rows:
        try:
            pid = int(pid)
        except (TypeError, ValueError):
            continue
        if pid <= 0:
            continue
        # 注意：_norm_path('') 会返回当前工作目录，不能拿空串当“路径”。
        norm = _norm_path(path) if str(path or '').strip() else ''
        if not norm:
            # 路径不可读：不能证明是本安装的进程，绝不能 taskkill。
            unknown.append({'pid': pid, 'path': '', 'cmdline': str(cmd or '')})
            continue
        if norm != want:
            continue
        cmd = str(cmd or '')
        if cmd.strip():
            argv = runtime_mode.split_windows_cmdline(cmd)
            if not argv or _norm_path(argv[0]) != want:
                continue
        matched.append({'pid': pid, 'path': str(path), 'cmdline': cmd})
    return matched, unknown, ok


def target_processes(target, exe=None):
    """目标安装目录里的本程序进程，带映像路径与命令行。

    v2.19.0：旧实现用 `Path.StartsWith(target)`，`C:\Program Files\WBOX`
    会命中 `C:\Program Files\WBOX2\WBOX.exe`（相邻安装），卸载时可能误杀。
    这里要求 **映像路径完全相等**；命令行可读时再要求 argv[0] 也指向同一
    文件，避免重命名 / 伪造路径。路径读不出来的同名进程不返回（无法证明
    归属，不能杀），由 `_scan_processes` 单独放进 unknown 供诊断。

    返回 [{'pid': int, 'path': str, 'cmdline': str}]；枚举失败返回 []。
    exe 可传 LEGACY_EXE：迁移旧 Wingman 安装时旧进程名与新名不同。
    """
    return _scan_processes(target, exe)[0]


def guard_pids(target, exe=None):
    """只找目标目录里的本程序进程（别动别的安装，多版本能共存）。"""
    return [p['pid'] for p in target_processes(target, exe)]


def close_panel_windows(target, exe=None):
    """请面板自己退出：给它的 Tk 顶层窗口发 WM_CLOSE。

    v2.14.1：stop_guard 以前只写 stop.flag（只有守护认），面板一直活到
    8 秒后被 taskkill /F。强杀不会走任何 finally，托盘图标就留在通知区——
    鼠标不扫过去不掉，用户看到的就是「托盘残余」。Tk 没绑 WM_DELETE_WINDOW，
    收到 WM_CLOSE 会销毁根窗口 → 面板走 <Destroy> → 正常摘图标后退出。
    只发 CLASS=TkTopLevel 的窗口，别碰托盘消息窗（那会把图标先摘了）。
    """
    # 保持 v2.18 行为：这里不剔除自身 PID。卸载进程自身没有 TkTopLevel
    # 窗口，即使命中也不会收到 WM_CLOSE；剔除反而会让 [G] 这类"同一进程
    # 内模拟面板"的既有回归失去意义。自杀风险由 stop_guard 的等待/强杀
    # 循环（均排除 me）兜住。
    pids = set(guard_pids(target, exe))
    if not pids:
        return 0
    u = ctypes.WinDLL('user32', use_last_error=True)
    from ctypes import wintypes
    u.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    u.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT,
                               wintypes.WPARAM, wintypes.LPARAM]
    u.GetWindowThreadProcessId.argtypes = [wintypes.HWND,
                                           ctypes.POINTER(wintypes.DWORD)]
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def _cb(hwnd, lp):
        pid = wintypes.DWORD(0)
        u.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        if pid.value not in pids:
            return True
        buf = ctypes.create_unicode_buffer(128)
        u.GetClassNameW(hwnd, buf, 128)
        if buf.value.startswith('TkTopLevel'):
            u.PostMessageW(hwnd, 0x0010, 0, 0)       # WM_CLOSE
            found.append(hwnd)
        return True

    u.EnumWindows(_cb, 0)
    return len(found)


def stop_guard(target, exe=None):
    # v2.6.0：卸载入口并进主 exe 后，卸载进程自己也是目标目录里的
    # 主 exe，会被 guard_pids 命中；不排除自身就会在卸载中途自杀。
    me = os.getpid()
    flag_path = os.path.join(target, 'stop.flag')
    try:
        os.makedirs(target, exist_ok=True)
        with open(flag_path, 'w', encoding='ascii') as f:
            f.write('stop')
    except OSError:
        pass
    # 守护认 stop.flag，面板不认：先请面板自己退（正常退出才会摘托盘图标），
    # 免得稍后连同它一起 taskkill /F。两轮足够覆盖“面板刚起来还没建窗口”，
    # 旧实现 4 轮 ×1.6s 会无谓拖慢 66 秒等待链。
    asked = 0
    for rnd in range(2):
        if rnd:
            time.sleep(1.2)
        try:
            n = close_panel_windows(target, exe)
        except Exception as e:
            print('[stop] 请求面板退出失败：%r' % (e,))
            n = 0
        asked += n
        if n:
            print('[stop] 已请求 %d 个面板窗口退出（第 %d 轮，累计 %d）'
                  % (n, rnd + 1, asked))
    stopped = False
    scan_ok = True
    left = []
    unknown = []
    # 轮询缩短到 6×0.4s，并加总时限：守护 2 秒内响应 stop.flag，再久只是
    # 拖时间；VM 上 WMI 卡顿曾把整条链路拖到 66 秒。
    poll_deadline = time.time() + 15
    for _ in range(6):
        time.sleep(0.4)
        matched, unknown, scan_ok = _scan_processes(target, exe, timeout=5)
        if not scan_ok:
            # 枚举失败不能当“没有守护”：立即失败并给出明确原因，
            # 不把「查不到」说成「已停止」，也不盲目 taskkill。
            break
        left = [p for p in matched if p['pid'] != me]
        if not left:
            stopped = True
            break
        if time.time() > poll_deadline:
            print('[stop] 目标进程在等待窗口内仍未退出：%s' % (left,))
            break
    if not stopped and scan_ok:
        # 只杀“映像路径完全相等（且命令行 argv[0] 一致）”的进程；
        # 路径不可读的同名进程只在下面诊断输出，绝不下杀手。
        for pid in [p['pid'] for p in left]:
            if pid != me:
                run([TASKKILL, '/F', '/PID', str(pid)], timeout=15)
        time.sleep(0.8)
        matched, unknown, scan_ok = _scan_processes(target, exe)
        if scan_ok:
            left = [p for p in matched if p['pid'] != me]
            stopped = not left
    if not stopped:
        # 不能让「没停掉」静默变成「文件删不掉再说」：调用方据此中止并
        # 如实报未完成。只列本次目标安装的 PID，不碰其它安装/无关进程。
        if not scan_ok:
            print('[stop] 无法枚举目标进程（CIM 空结果未获兜底确认，'
                  '或 WMI/Get-Process 都不可用或超时），'
                  '不能确认守护已停止，按未完成处理')
        else:
            print('[stop] 目标安装仍有进程未退出：%s' % (left or '未知'))
    if unknown:
        # VM 实测 PID 1720 的 Path 为空：这类进程无法证明归属，既不能杀，
        # 也不当成本安装守护，只输出 PID 供人工诊断。
        print('[stop] 有 %d 个同名进程无法读取映像路径（PID %s），'
              '未终止也未计入本安装守护'
              % (len(unknown), [p['pid'] for p in unknown]))
    # 兜底：只要有一个进程没走到正常退出（面板异常死亡 / 最终仍被 taskkill
    # /F），通知区就会留一枚死图标，用户不把鼠标移过去就不掉。装包/卸载结束
    # 时替他扫一遍；nudge 自己会检查「用户 1.2 秒没动键鼠」，不抢指针。
    try:
        import tray_clean
        tray_clean.nudge()
    except Exception:
        pass
    return stopped


def delete_task(task):
    rc, out = run([SCHTASKS, '/Delete', '/TN', task, '/F'])
    if rc == 0:
        return True
    rc2, out2 = ps("Unregister-ScheduledTask -TaskName '%s' -Confirm:$false"
                   % task.replace("'", "''"), timeout=60)
    return rc2 == 0


def _task_exists(task):
    """卸载失败时才用来区分「本来就不存在」和「删不掉」。"""
    try:
        rc, _out = run([SCHTASKS, '/Query', '/TN', task])
        return rc == 0
    except Exception:
        return True          # 确认不了就按仍存在处理，宁可报未完成


def _uninstall_key_exists():
    """卸载注册表项是否仍在（查不了按仍在处理，不谎报已删）。"""
    try:
        import winreg
        try:
            k = winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, UNINST_KEY)
        except FileNotFoundError:
            return False
        except OSError:
            return True
        try:
            if hasattr(winreg, 'CloseKey'):
                winreg.CloseKey(k)
        except Exception:
            pass
        return True
    except Exception:
        return True


def user_plugin_names(target):
    """目标目录里**非内置**的插件目录名（即用户自己放进去的插件）。

    只看目录、不看文件：插件必须是 plugins\\<id>\\plugin.json 这种结构，
    散落在 plugins\\ 根上的零散文件不属于任何插件，不参与保留/备份。
    """
    root = os.path.join(target, 'plugins')
    try:
        names = sorted(os.listdir(root))
    except OSError:
        return []
    out = []
    for name in names:
        if name in BUILTIN_PLUGINS:
            continue
        if os.path.isdir(os.path.join(root, name)):
            out.append(name)
    return out


def backup_root():
    """用户插件备份根：%LOCALAPPDATA%\\WBOX（v2.11.0 改名，旧 Wingman 由安装器归并）。"""
    local = os.environ.get('LOCALAPPDATA') or os.path.join(
        os.environ.get('USERPROFILE', ''), 'AppData', 'Local')
    return os.path.join(local, 'WBOX')


def backup_user_plugins(target, log):
    """卸载前把用户自装插件备份到 %LOCALAPPDATA%\\WBOX\\removed-plugins-<时间戳>\\。

    卸载会把整个安装目录删掉，用户自己放进 plugins\\ 的插件不该跟着消失。
    备份失败不阻止卸载（用户点卸载时，删干净比保插件更要紧），但要留日志：
    返回备份目录，没有可备份的内容或失败时返回 ''。
    """
    names = user_plugin_names(target)
    if not names:
        return ''
    dst_root = os.path.join(backup_root(),
                            'removed-plugins-%s' % time.strftime('%Y%m%d-%H%M%S'))
    try:
        os.makedirs(dst_root, exist_ok=True)
    except OSError as e:
        log_line('用户插件备份目录创建失败：%r（继续卸载）' % (e,), log)
        return ''
    saved = []
    for name in names:
        try:
            shutil.copytree(os.path.join(target, 'plugins', name),
                            os.path.join(dst_root, name))
            saved.append(name)
        except Exception as e:
            log_line('用户插件 %s 备份失败：%r（继续卸载）' % (name, e), log)
    if not saved:
        shutil.rmtree(dst_root, ignore_errors=True)
        log_line('没有可备份的用户插件，继续卸载', log)
        return ''
    log_line('已备份 %d 个用户自装插件到：%s' % (len(saved), dst_root), log)
    return dst_root


def _autostart_points_to(raw, exe):
    """Run 值是否是「本次安装的 exe + 普通用户模式」。

    归属判断用与面板同一份 Windows 命令行拆分语义（runtime_mode），只删
    确认属于本安装的项；旧安装路径 / 管理员模式 / 无法解析的值一律保留。
    """
    argv = runtime_mode.split_windows_cmdline(raw)
    if not argv:
        return False
    try:
        target = os.path.normcase(os.path.abspath(str(argv[0])))
        wanted = os.path.normcase(os.path.abspath(exe))
    except Exception:
        return False
    if target != wanted:
        return False
    low = [str(a).lower() for a in argv[1:]]
    mode = ''
    for i, arg in enumerate(low):
        if arg.startswith('--mode='):
            mode = arg.split('=', 1)[1]
        elif arg == '--mode' and i + 1 < len(low):
            mode = low[i + 1]
    return mode == 'user'


def remove_user_autostart(target, log=None):
    """清理各用户 HKU\\<SID>\\...\\Run 下属于本次安装的 WBOX 普通模式自启。

    卸载进程若已提权，HKCU 只代表当前（提权）账户；给别人装过普通模式的
    机器上，真正写过 Run 值的 SID 在 HKU 下。这里逐个枚举：
      - 只删值名为 WBOX、命令行指向 `<target>\\WBOX.exe` 且含 --mode=user 的项；
      - 其他安装路径 / 管理员模式 / 无法确认归属的值原样保留并记日志；
      - 无权限 / 枚举失败 / 查询失败都记录具体 SID 与原因，返回 False，
        不把「没检查到」说成「已清理」。
    """
    exe = os.path.join(target, APP_EXE)
    try:
        import winreg
    except Exception as e:
        log_line('无法访问注册表（%r），用户级自启项未清理' % (e,), log)
        return False
    try:
        sids = []
        i = 0
        while True:
            try:
                sid = str(winreg.EnumKey(winreg.HKEY_USERS, i))
            except OSError:
                break
            i += 1
            if sid.upper().startswith('S-'):
                sids.append(sid)
    except OSError as e:
        log_line('枚举 HKU 失败：%r，无法确认用户级自启项已清理' % (e,), log)
        return False
    if not sids:
        log_line('HKU 下没有可检查的用户配置单元，无法确认用户级自启项已清理', log)
        return False
    problems = []
    for sid in sids:
        if sid.upper() in SYSTEM_SIDS:
            continue
        run_path = '%s\\%s' % (sid, RUN_KEY)
        try:
            with winreg.OpenKey(winreg.HKEY_USERS, run_path, 0,
                                winreg.KEY_QUERY_VALUE
                                | winreg.KEY_SET_VALUE) as k:
                try:
                    raw, _typ = winreg.QueryValueEx(k, RUN_VALUE)
                except FileNotFoundError:
                    continue
                except OSError as e:
                    problems.append('%s（读取失败：%s）' % (sid, e))
                    log_line('无法读取 HKU\\%s 的自启值：%r' % (sid, e), log)
                    continue
                if not _autostart_points_to(raw, exe):
                    log_line('保留 HKU\\%s 的 Run\\%s（不属于本次安装的普通模式）'
                             % (sid, RUN_VALUE), log)
                    continue
                winreg.DeleteValue(k, RUN_VALUE)
                log_line('已清理 HKU\\%s 的开机自启项' % sid, log)
        except FileNotFoundError:
            continue                       # 该用户没有 Run 键
        except PermissionError:
            problems.append('%s（拒绝访问）' % sid)
            log_line('无法检查 HKU\\%s 的自启项：拒绝访问' % sid, log)
        except OSError as e:
            problems.append('%s（%s）' % (sid, e))
            log_line('无法检查 HKU\\%s 的自启项：%r' % (sid, e), log)
    if problems:
        log_line('有 %d 个用户配置单元未能检查，不能确认其自启项已清理：%s'
                 % (len(problems), '、'.join(problems)), log)
        return False
    return True


def write_uninstall_key(target):
    # v2.6.0：UninstallString 指向主 exe 的 /uninstall（卸载逻辑在
    # uninstall_core，随主 exe 冻结）。旧版指向 Uninstall_Wingman.exe
    # 全量副本，那份 +5.81 MB 的拷贝不再放置。
    exe = os.path.join(target, APP_EXE)
    try:
        import winreg
        with winreg.CreateKey(winreg.HKEY_LOCAL_MACHINE, UNINST_KEY) as k:
            winreg.SetValueEx(k, 'DisplayName', 0, winreg.REG_SZ, 'WBOX')
            winreg.SetValueEx(k, 'DisplayVersion', 0, winreg.REG_SZ, VERSION)
            winreg.SetValueEx(k, 'Publisher', 0, winreg.REG_SZ, 'local')
            winreg.SetValueEx(k, 'InstallLocation', 0, winreg.REG_SZ, target)
            winreg.SetValueEx(k, 'DisplayIcon', 0, winreg.REG_SZ, exe)
            winreg.SetValueEx(k, 'UninstallString', 0, winreg.REG_SZ,
                              '"%s" /uninstall' % exe)
            winreg.SetValueEx(k, 'QuietUninstallString', 0, winreg.REG_SZ,
                              '"%s" /S /uninstall' % exe)
            winreg.SetValueEx(k, 'NoModify', 0, winreg.REG_DWORD, 1)
            winreg.SetValueEx(k, 'NoRepair', 0, winreg.REG_DWORD, 1)
        return True
    except Exception:
        return False


def drop_uninstall_key():
    try:
        import winreg
        winreg.DeleteKey(winreg.HKEY_LOCAL_MACHINE, UNINST_KEY)
        return True
    except Exception:
        return False


def _spawn(args):
    """脱离父进程启动，父进程退出后子进程继续干活。"""
    try:
        subprocess.Popen(args, creationflags=0x00000008)   # DETACHED_PROCESS
        return True
    except Exception:
        return False


def _delete_on_reboot(path):
    """兜底：让系统在下次重启时删掉这个文件（删不掉自己时的最后手段）。"""
    try:
        f = ctypes.windll.kernel32.MoveFileExW
        f.argtypes = [ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_uint32]
        f.restype = ctypes.c_int
        return bool(f(path, None, 4))       # MOVEFILE_DELAY_UNTIL_REBOOT
    except Exception:
        return False


def _detached_cmd(script):
    """脱离父进程跑一段 cmd 脚本（父进程退出后继续执行）。

    两个实测坑（2026-11-16，v2.6.0 卸载链验证时定位）：
    1) Popen 列表形式会被 list2cmdline 把内嵌引号转义成 \\"，cmd 不认，
       整条脚本静默失败——必须传整条命令行字符串。
    2) cmd /c 遇到"多引号+特殊字符"会剥掉首尾引号导致语法破碎，
       要再包一层外引号并用 /S 让 cmd 原样执行内层。
    延时载体用 ping 不用 timeout：timeout 在无控制台进程里立即报错退出，
    延时归零，rmdir 会撞上还活着的卸载进程。
    """
    return subprocess.Popen('%s /s /c "%s"' % (CMD, script),
                            creationflags=0x00000008)   # DETACHED_PROCESS


# v2.19.0：卸载结果不再用一个 True 糊过去。系统项清理完、但安装目录里
# 还有本进程自己锁定的文件时，只能交棒给退出后的清理脚本；这时绝不能
# 对用户说「卸载完成」，也不能声称目录已删。
UNINSTALL_DONE = 'done'
UNINSTALL_DEFERRED = 'deferred'
UNINSTALL_FAILED = 'failed'
# 文件已删净，但计划任务/卸载注册表项/用户自启等系统项确认未清理。
# 不能报「完成」，也不能吞成 0；静默卸载与 FAILED 同为 1。
UNINSTALL_INCOMPLETE = 'incomplete'


def uninstall_rc(state):
    """静默卸载退出码：DONE=0、DEFERRED=2（文件待退出后删）、其余=1。"""
    if state == UNINSTALL_DONE:
        return 0
    if state == UNINSTALL_DEFERRED:
        return 2
    return 1


# 非提权 `/uninstall` 用 runas 拉起**另一份**具备管理员令牌的进程后就返回。
# ShellExecuteW 不给我们子进程句柄，父进程拿不到真实结果；返回 0 会让
# `/S` 调用方把“只发起了提权”误读成“卸载成功”。用独立码 3 明确表示
# “已请求提权，结果未回传”，自动化应以管理员身份直接调用才能拿到 0/2/1。
RC_ELEVATION_REQUESTED = 3


def _batch_escape(text):
    """把路径安全地放进 cmd 批处理：`%` 写成 `%%`，危险字符直接拒绝。

    批处理里 `%` 会二次展开；含 `"` 的值会截断/拼接引号，CR/LF/NUL 会
    截断语句——这些值不可能来自合法 Windows 路径，只可能来自伪造的
    `/DIR` 参数。与其“尽力转义”，不如拒绝并在日志里说明，避免把用户
    可控文本拼进提权 cmd 的命令语法。
    """
    text = str(text)
    for ch in ('"', '\r', '\n', '\x00'):
        if ch in text:
            raise ValueError('路径含无法安全写入批处理的字符 %r：%r'
                             % (ch, text))
    return text.replace('%', '%%')


def cleanup_script(pid, target, log_path):
    """生成「等本进程退出 -> 重试删除安装目录 -> 记日志」的 cmd 脚本。

    为什么必须等 PID：安装目录里的 WBOX.exe 正被卸载进程自己映射，任何
    固定延时（旧实现 ping -n 3）都可能撞上还在显示的确认框，rmdir 删到
    被锁文件就停下，留下 exe/dll/tcl（VM 实测 16 项）。这里按 PID 等
    卸载进程真正退出再删；20 次重试覆盖杀软/索引器短暂占用。
    """
    lines = [
        '@echo off',
        'setlocal EnableExtensions DisableDelayedExpansion',
        # 脚本由卸载进程启动，会继承它的工作目录；若 cwd 在安装目录里，
        # 即使卸载进程已退出，cmd 自己也会让 rmdir 报拒绝访问。先切到
        # SystemRoot 再删，才能真的删掉目标目录（不能靠“多等几秒”）。
        'cd /d "%SystemRoot%"',
        'set "TARGET=%s"' % _batch_escape(target),
        'set "LOG=%s"' % _batch_escape(log_path),
        'set "PID=%d"' % int(pid),
        # 等待必须用能可靠判断"进程还在不在"的原语。v2.19.0 实测：
        # `tasklist | find` 在脱离控制台的子进程里会卡住/输出为空，
        # 等待循环直接失效；PATH 里 Git 的 GNU find 还会把 /I 当路径。
        # PowerShell 的 Get-Process -Id 在无控制台时工作正常，
        # 1200×0.5s 上限兜底（超时后照常尝试删除并如实记 incomplete）。
        '"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0'
        '\\powershell.exe" -NoProfile -NonInteractive -Command '
        '"$p=%PID%; $n=0; while ((Get-Process -Id $p '
        '-ErrorAction SilentlyContinue) -and $n -lt 1200) '
        '{ Start-Sleep -Milliseconds 500; $n++ }"',
        'set /a N=0',
        ':retry',
        'if not exist "%TARGET%" goto done',
        'rmdir /s /q "%TARGET%" >nul 2>&1',
        'if not exist "%TARGET%" goto done',
        'set /a N+=1',
        'if %N% GEQ 20 goto failed',
        '>nul "%SystemRoot%\\System32\\ping.exe" -n 2 127.0.0.1',
        'goto retry',
        ':done',
        # 展开值一律放在双引号里：`& | > < ^` 在引号内按字面处理，且
        # setlocal DisableDelayedExpansion 让 `!` 不再触发延迟展开。
        # 这样即使 /DIR 是伪造的文本，也不会在提权 cmd 里变成命令。
        '>>"%LOG%" echo cleanup done: "%TARGET%"',
        'del /f /q "%~f0" >nul 2>&1',
        'exit /b 0',
        ':failed',
        '>>"%LOG%" echo cleanup incomplete: "%TARGET%"',
        'del /f /q "%~f0" >nul 2>&1',
        'exit /b 1',
    ]
    return '\r\n'.join(lines) + '\r\n'


def _script_dirs():
    """退出后清理脚本的候选目录（按顺序，去重）。

    提权进程的 TEMP 可能来自另一个账户/被策略改坏（目录不存在、指向
    已卸载用户配置），直接 `%TEMP%\\x.cmd` 会 FileNotFoundError。这里
    不假设 TEMP 可用，逐级回退到系统级可写目录。
    """
    cands = []
    seen = set()

    def add(value):
        try:
            d = os.path.abspath(str(value or '').strip())
        except Exception:
            return
        key = os.path.normcase(d)
        if key not in seen:
            seen.add(key)
            cands.append(d)

    for getter in (tempfile.gettempdir,
                   lambda: os.environ.get('TEMP'),
                   lambda: os.environ.get('TMP'),
                   lambda: os.path.join(
                       os.environ.get('SystemRoot', r'C:\Windows'), 'Temp'),
                   lambda: os.path.join(
                       os.environ.get('ProgramData', r'C:\ProgramData'),
                       'WBOX')):
        try:
            add(getter())
        except Exception:
            pass
    return cands


def _writable_script_dirs(log, tried=None):
    """返回**实测可写**的全部候选目录（按优先级）。

    2026-11-25 VM 验收：短路径形态的 TEMP 下探针可写，随后写
    `wbox_cleanup_<pid>.cmd` 却 FileNotFoundError(2)（杀软/清理服务把刚写
    的脚本吃掉也会表现成 sizes 读取失败）。只认第一个可写目录不够——
    落盘失败必须能继续试下一个候选，而不是直接 FAILED。
    """
    tried = tried if tried is not None else []
    ok = []
    for d in _script_dirs():
        probe = os.path.join(d, 'wbox_script_%d.probe' % os.getpid())
        try:
            os.makedirs(d, exist_ok=True)
            if not os.path.isdir(d):
                raise OSError('不是目录')
            with open(probe, 'w', encoding='ascii') as f:
                f.write('ok')
            os.remove(probe)
            ok.append(d)
        except Exception as e:
            tried.append('%s（%r）' % (d, e))
            try:
                if os.path.isfile(probe):
                    os.remove(probe)
            except OSError:
                pass
    if not ok:
        log_line('找不到可写的临时目录来创建卸载清理脚本；已尝试：%s'
                 % ('；'.join(tried) or '无候选目录'), log)
    return ok


def _writable_script_dir(log):
    """返回第一个**实测可写**的目录；都不行就返回 '' 并记录尝试详情。"""
    dirs = _writable_script_dirs(log)
    return dirs[0] if dirs else ''


def safe_log_path():
    """返回一个现存可用的 `wbox_setup.log` 路径；临时目录异常时返回 ''。

    调用方不能再直接 `os.path.join(tempfile.gettempdir(), ...)`：提权进程
    的 TEMP 可能指向不存在/已卸载用户的目录，`gettempdir()` 本身也可能
    抛异常。日志写不进去是小事，卸载流程因为拼日志路径而崩掉才是大事。
    """
    for d in _script_dirs():
        try:
            if d and os.path.isdir(d):
                return os.path.join(d, 'wbox_setup.log')
        except Exception:
            pass
    return ''


def _mbcs_lossless(text):
    """文本能否用当前系统 ANSI 代码页（mbcs）无损写进 .cmd。

    cmd 按 ANSI 代码页解释批处理文件。旧实现 `encoding='mbcs',
    errors='replace'` 会把 cp936 表示不了的字符（如 emoji）悄悄换成 `?`，
    脚本于是删另一个路径/删不掉，却仍记 cleanup done。写脚本前必须做
    round-trip 校验：编码失败，或解码回来不等于原文，都视为不可交棒。
    """
    text = str(text)
    try:
        return text.encode('mbcs').decode('mbcs') == text
    except Exception:
        return False


def _write_cleanup_script(bat, content):
    """落盘清理脚本并确认非空；失败原样抛出，由调用方换候选目录重试。

    单独成函数是为了让回归测试能精确模拟“探针可写、真正写 .cmd 时
    FileNotFoundError(2)”（VM 短路径 TEMP + 杀软/清理服务的组合）。
    """
    # 脚本内容已经自带 \r\n；newline='' 原样落盘。写成 newline='\r\n'
    # 会把每个换行变成 \r\r\n（cmd 解析不稳定）。
    with open(bat, 'w', encoding='mbcs', errors='replace', newline='') as f:
        f.write(content)
    size = os.path.getsize(bat)
    if size <= 0:
        raise OSError('脚本写入为空')


def schedule_cleanup(target, log=None, pid=None, log_path=None):
    """启动脱离的清理脚本，等 pid 退出后删除 target。

    返回 True 只代表「脚本已创建成功且已启动」；任何创建/写入/启动失败
    都返回 False（调用方据此报 FAILED，不能说「关闭后自动删除」）。
    """
    pid = os.getpid() if pid is None else int(pid)
    bat = ''
    d_used = ''
    tried = []
    try:
        dirs = _writable_script_dirs(log, tried)
        if not dirs:
            return False
        for d in dirs:
            try:
                # 每个候选目录单独生成内容：未显式给 log_path 时落在本目录。
                content = cleanup_script(
                    pid, target,
                    log_path or os.path.join(d, 'wbox_setup.log'))
            except Exception as e:
                log_line('准备退出后清理脚本失败：%r' % (e,), log)
                return False
            # 先做无损校验再落盘：脚本一旦被有损替换，rmdir 目标就不是用户
            # 真正要删的目录，还会写出 cleanup done。宁可诚实失败，请用户手动删。
            if not _mbcs_lossless(content):
                log_line('目标路径或日志路径含当前系统代码页无法无损表示的'
                         '字符，退出后清理交棒取消；关闭本程序后需手动删除：%s'
                         % target, log)
                return False
            bat = os.path.join(d, 'wbox_cleanup_%d.cmd' % pid)
            try:
                # 探针与落盘之间目录可能被清理服务/短路径别名变化弄没，
                # 这里重新确保目录存在再写（VM 的 FileNotFoundError(2)）。
                os.makedirs(d, exist_ok=True)
                if not os.path.isdir(d):
                    raise FileNotFoundError(2, '候选目录不存在', d)
                _write_cleanup_script(bat, content)
            except Exception as e:
                # 杀软/清理服务可能在写入后立刻删掉脚本，getsize 会报
                # FileNotFoundError(2)。换下一个候选目录重试，不谎报成功。
                tried.append('%s（%r）' % (bat, e))
                try:
                    if os.path.isfile(bat):
                        os.remove(bat)
                except OSError:
                    pass
                bat = ''
                continue
            d_used = d
            break
        if not d_used:
            log_line('无法创建退出后清理脚本；已尝试：%s'
                     % ('；'.join(tried) or '无候选目录'), log)
            return False
    except Exception as e:      # 准备阶段绝不把异常抛给卸载流程
        log_line('准备退出后清理脚本失败%s：%r'
                 % ('（%s）' % bat if bat else '', e), log)
        if bat:
            try:
                os.remove(bat)
            except OSError:
                pass
        return False
    try:
        # cwd 也切到系统目录：调用方若在安装目录里运行，Popen 继承的 cwd
        # 会让脚本自身的 cmd 锁住目标目录（见 cleanup_script 里的 cd）。
        kw = {'creationflags': 0x00000008, 'close_fds': True}
        sysroot = os.environ.get('SystemRoot') or r'C:\Windows'
        if os.path.isdir(sysroot):
            kw['cwd'] = sysroot
        subprocess.Popen([CMD, '/c', bat], **kw)
    except Exception as e:
        log_line('退出后清理脚本启动失败：%s（%r）' % (bat, e), log)
        try:
            os.remove(bat)
        except OSError:
            pass
        return False
    log_line('已安排退出后清理安装目录（脚本 %s，等待进程 %d 退出）：%s'
             % (bat, pid, target), log)
    return True


def _is_inside(path, target):
    try:
        return os.path.normcase(os.path.abspath(path)).startswith(
            os.path.normcase(os.path.abspath(target)) + os.sep)
    except Exception:
        return False


def _leave_target_cwd(target, log=None):
    """工作目录在安装目录里时先切走，否则 Windows 永远删不掉该目录。

    RemoveDirectory 在「有任何进程把该目录当工作目录」时返回拒绝访问。
    提权副本/从安装目录启动的 Setup 会继承 cwd（或 ShellExecute 保留），
    即使 exe 已在 %TEMP%，rmtree 也会失败——VM 复验「提权子进程目标没删」
    的一条可解释路径。这里只改自己的 cwd，不动目标目录、不猜别的进程。
    """
    try:
        cwd = os.getcwd()
    except Exception:
        return False
    # cwd 恰好等于安装目录也算（_is_inside 只认子路径，不含自身）。
    try:
        same = os.path.normcase(os.path.abspath(cwd)) == \
            os.path.normcase(os.path.abspath(target))
    except Exception:
        same = False
    if not same and not _is_inside(cwd, target):
        return False
    dest = os.environ.get('SystemRoot') or r'C:\Windows'
    try:
        if not os.path.isdir(dest):
            dest = os.path.splitdrive(os.path.abspath(target))[0] + os.sep
        os.chdir(dest)
        log_line('工作目录在安装目录内，已切换到 %s 以便删除：%s'
                 % (dest, target), log)
        return True
    except Exception as e:
        log_line('工作目录在安装目录内且无法切换（%r）；目录可能删不掉：%s'
                 % (e, target), log)
        return False


def _remove_install_dir(target, log, me=None, info=None):
    """删安装目录并**验证**结果，返回 UNINSTALL_{DONE,DEFERRED,FAILED}。

    卸载进程自己在目标目录里时，exe/dll 一定删不掉；先同步删掉能删的，
    再把剩余部分交棒给退出后脚本。不能删又交不了棒就是 FAILED，绝不
    返回成功。
    """
    _leave_target_cwd(target, log)
    if info is None:
        info = {}
    me = os.path.abspath(sys.executable if me is None else me)
    # 交棒脚本要把最终成功/失败写回**调用方同一份日志**；候选脚本目录与
    # 日志目录不一致时（TEMP 不可写退回 ProgramData 等）不能各写各的。
    script_log = log if isinstance(log, str) and log else None
    if _is_inside(me, target):
        shutil.rmtree(target, ignore_errors=True)
        if not os.path.isdir(target):
            log_line('已删除目录：%s' % target, log)
            return UNINSTALL_DONE
        if schedule_cleanup(target, log, log_path=script_log):
            log_line('安装目录仍有文件被本程序占用，将在退出后自动删除：%s'
                     % target, log)
            return UNINSTALL_DEFERRED
        if not (_mbcs_lossless(target)
                and (not script_log or _mbcs_lossless(script_log))):
            # 区分“被占用删不掉”和“代码页写不进脚本”：后者重试/关窗口
            # 都没用，只能让用户关掉程序后手动删，结果框也要换一种说法。
            info['files_unsupported'] = True
            log_line('安装路径或日志路径含当前系统代码页无法无损表示的字符，'
                     '无法创建退出后清理脚本；关闭本程序后需手动删除：%s'
                     % target, log)
        else:
            log_line('安装目录未能删除，且无法安排退出后清理：%s' % target, log)
        return UNINSTALL_FAILED
    shutil.rmtree(target, ignore_errors=True)
    if os.path.isdir(target):
        log_line('安装目录未能完全删除（可能被其他进程占用）：%s' % target, log)
        return UNINSTALL_FAILED
    log_line('已删除目录：%s' % target, log)
    return UNINSTALL_DONE


def uninstall(target, task, log, issues=None, info=None):
    """执行卸载；返回 UNINSTALL_* 状态。

    issues（可选 list）：调用方传入以收集「文件删了但系统项没清掉」这类
    关键失败，用于结果框/静默退出码，不再把删除任务/注册表失败吞成完成。
    info（可选 dict）：回传 `files_deferred=True`，供调用方区分「安装目录
    已删除」和「文件还在等退出后清理」两种 INCOMPLETE 文案。
    """
    if issues is None:
        issues = []
    if info is None:
        info = {}
    # v2.13.0：卸载也走事务状态。卸载比安装更容易被打断（目录里还有正在
    # 退出的守护、杀软锁着文件），下次启动安装器/守护时能识别"删了一半"。
    import install_txn
    prev = install_txn.recover(target, log=lambda m: log_line(m, log))
    if prev.get('action'):
        log_line('上次卸载未正常结束：%s' % prev.get('text'), log)
    txn = install_txn.begin('uninstall', target, task)
    log_line('停止守护', log)
    if not stop_guard(target):
        log_line('停止目标安装的进程失败：仍有进程占用，卸载未完成', log)
        return UNINSTALL_FAILED
    # 用户自装插件先备份：下一步会把整个安装目录删掉，插件作者的东西不该跟着没。
    backup = backup_user_plugins(target, log)
    if backup:
        log_line('用户插件备份位置：%s' % backup, log)
    install_txn.step(txn, 'backup_plugins', 'task')
    log_line('删除计划任务 %s' % task, log)
    if not delete_task(task) and _task_exists(task):
        issues.append('计划任务 %s 未能删除' % task)
        log_line('计划任务 %s 删除失败且仍存在；卸载后需手动删除' % task, log)
    install_txn.step(txn, 'task_deleted', 'shortcuts')
    sm_root = os.path.join(os.environ.get('ProgramData', r'C:\ProgramData'),
                           'Microsoft', 'Windows', 'Start Menu', 'Programs')
    desktop = os.path.join(os.environ.get('USERPROFILE', ''), 'Desktop')
    # v2.10.0 起入口叫 WBOX；v2.11.0 系统标识也全量改名，
    # 旧 Wingman 的开始菜单目录 / 桌面 lnk / 任务 / 注册表键一并清残留。
    for p in (os.path.join(sm_root, 'WBOX'), os.path.join(sm_root, 'Wingman'),
              os.path.join(desktop, 'WBOX 设置.lnk'),
              os.path.join(desktop, '僚机 Wingman 设置.lnk')):
        try:
            if os.path.isdir(p):
                shutil.rmtree(p, ignore_errors=True)
            elif os.path.isfile(p):
                os.remove(p)
        except OSError:
            pass
    delete_task(LEGACY_TASK)
    try:
        import winreg
        winreg.DeleteKey(winreg.HKEY_LOCAL_MACHINE, LEGACY_KEY)
    except Exception:
        pass
    drop_uninstall_key()
    if _uninstall_key_exists():
        issues.append('卸载注册表项未能删除（%s）' % UNINST_KEY)
        log_line('卸载注册表项仍存在；「设置 → 应用」可能继续显示 WBOX', log)
    if issues:
        log_line('快捷方式已处理；以下系统项未能清理：%s'
                 % '；'.join(issues), log)
    else:
        log_line('已清理快捷方式与注册表项', log)
    install_txn.step(txn, 'registry_dropped', 'files')

    # v2.19.0：旧实现只要“交棒给延时 rmdir”就返回 True，固定 2 秒后
    # rmdir 往往撞上仍在显示确认框的卸载进程，exe/dll/tcl 保留下来，
    # 界面却已经弹了「卸载完成」。现在先删能删的、再验证；剩下的是
    # 本进程自身占用时，交给「等 PID 退出 + 20 次重试」的脚本，并返回
    # DEFERRED（不是成功），界面据此如实提示。
    state = _remove_install_dir(target, log, info=info)
    # 记录文件是否仍在等退出后删除：INCOMPLETE 的文案必须据此区分，
    # 不能对交棒场景说「安装目录已删除」。
    info['files_deferred'] = (state == UNINSTALL_DEFERRED)
    if state == UNINSTALL_DONE:
        if issues:
            # 文件删净但任务/注册表/自启还在：不能算「卸载完成」。
            state = UNINSTALL_INCOMPLETE
            install_txn.step(txn, 'files_deleted', 'incomplete')
            log_line('安装目录已删除，但系统项未清理干净：%s'
                     % '；'.join(issues), log)
        else:
            install_txn.step(txn, 'files_deleted', 'done')
            install_txn.finish(txn)
    elif state == UNINSTALL_DEFERRED:
        if issues:
            # 文件等退出后删 + 系统项残留：统一按 INCOMPLETE/1 上报，
            # 否则静默调用方会把“任务/注册表没清掉”误读成需要重启即可。
            state = UNINSTALL_INCOMPLETE
            install_txn.step(txn, 'files_deferred', 'incomplete')
            log_line('安装目录仍有文件待退出后删除，且系统项未清理干净：%s'
                     % '；'.join(issues), log)
        else:
            # 事务日志**故意不清理**：退出后脚本若仍删不掉，下次运行
            # recover() 会报“卸载未删干净”，而不是假装成功。
            install_txn.step(txn, 'files_deferred', 'deferred')
    me = os.path.abspath(sys.executable)
    # 只要安装目录确实不在了（DONE，或文件已删但系统项残留的 INCOMPLETE），
    # 从 %TEMP% 跑起来的临时副本就可以自删；拿不到 TEMP 时按“不在 TEMP”
    # 处理，不能让异常从卸载流程里冒出去。
    files_gone = (state in (UNINSTALL_DONE, UNINSTALL_INCOMPLETE)
                  and not info.get('files_deferred'))
    try:
        in_temp = os.path.normcase(me).startswith(
            os.path.normcase(tempfile.gettempdir()))
    except Exception:
        in_temp = False
    if files_gone and not _is_inside(me, target) and in_temp:
        # 自己是从 %TEMP% 跑起来的临时副本（Setup onefile 路径），
        # 目标目录已确认删除，退出后把自个儿删掉。
        _detached_cmd('"%s" -n 3 127.0.0.1 >nul & del /f /q "%s"'
                      % (os.path.join(SYS32, 'ping.exe'), me))
        _delete_on_reboot(me)
    return state


def uninstall_message(state, target, log, issues=None, files_deferred=False,
                      files_unsupported=False):
    """卸载结果框文案/图标（主 exe 与 Setup 共用，口径一致）。"""
    issues = issues or []
    extra = ''
    if issues:
        extra = '\n\n以下系统项未能清理：\n' + '\n'.join(
            '- ' + str(s) for s in issues)
    if state == UNINSTALL_DONE:
        return '卸载完成。' + extra, 0x40
    if state == UNINSTALL_DEFERRED:
        text = ('安装目录中仍有少量文件正被本程序占用，将在本窗口关闭后'
                '自动删除：\n%s\n\n如关闭后目录仍在，请重启后手动删除。'
                % target)
        return text + extra, 0x40
    if state == UNINSTALL_INCOMPLETE and files_deferred:
        # 组合场景：文件还在等退出后删，系统项也没清干净。绝不能说
        # 「安装目录已删除」——那是另一种 INCOMPLETE。
        return ('卸载没有完全完成：安装目录中仍有文件待本程序退出后自动删除，'
                '且系统项未清理干净。' + extra
                + '\n\n如关闭后目录仍在，请重启后手动删除；详情见日志：\n%s'
                % (log or '（无可用日志目录）')), 0x30
    if state == UNINSTALL_INCOMPLETE:
        return ('安装目录已删除，但卸载没有完全完成。' + extra
                + '\n\n请按上面提示手动处理；详情见日志：\n%s'
                % (log or '（无可用日志目录）')), 0x30
    if files_unsupported:
        # 代码页不支持不是“再试一次”能解决的：必须明确让用户关掉程序后
        # 手动删，并保留实际目录与可用日志路径，避免用户以为已自动清理。
        return ('卸载未完成：当前系统代码页不支持该安装路径，无法安排'
                '退出后自动清理。\n\n请在关闭本程序后手动删除：\n%s'
                % target + extra
                + '\n\n详情见日志：\n%s'
                % (log or '（无可用日志目录）')), 0x10
    return ('卸载未完成：仍有进程占用或文件无法删除。' + extra
            + '\n\n请关闭所有 WBOX 窗口/守护后重试；详情见日志：\n%s'
            % (log or '（无可用日志目录）')), 0x10


def finalize_state(state, issues, info=None):
    """把调用方后来发现的系统项失败（如 HKU 自启）并入最终状态。

    DEFERRED（文件等退出后删）本身不是失败；一旦同时有系统项残留，
    就升级为 INCOMPLETE/1，避免静默调用方误读成“重启即可”。
    info 里的 files_deferred 保留给文案使用。
    """
    if state in (UNINSTALL_DONE, UNINSTALL_DEFERRED) and issues:
        return UNINSTALL_INCOMPLETE
    return state


def main(argv=None):
    """WBOX.exe /uninstall 入口（v2.6.0，注册表 UninstallString 指向这里）。"""
    args = arg_map(sys.argv[1:] if argv is None else argv)
    # 未提权时 ensure_admin() 用 runas 拉起的是**另一份进程**：父进程
    # 必须立刻退出，绝不能在“等 UAC/子进程干活”的同时自己也去卸载。
    # v2.19.0 实测：父进程继续调用 uninstall()，会和子进程一起删同一个
    # 目录/任务，出现重复卸载与互相加锁。
    # ShellExecuteW 不给子进程句柄，真实结果无法回传；因此这里绝不返回 0
    # （0 只属于子进程真正完成），而是用 RC_ELEVATION_REQUESTED 明确表示
    # “已发起提权、结果由子进程负责”。
    if not is_admin():
        # 留一条交棒记录：父进程 rc=3 只证明“提权请求发出去了”，
        # 复验时要靠子进程自己的日志确认它真的起来干活（VM 复验发现
        # 子进程无日志时，这行能区分“没发起”和“发起了但没起来”）。
        log_line('未提权，尝试以管理员身份重新启动：%r' % (sys.argv,),
                 safe_log_path())
        ok = ensure_admin()
        log_line('提权请求%s；真实卸载结果由提权子进程负责'
                 % ('已发起（rc=3，不代表完成）' if ok else '被拒绝或失败（rc=1）'),
                 safe_log_path())
        return RC_ELEVATION_REQUESTED if ok else 1
    target = resolve_target(args)
    task = resolve_task(args)
    # 无可用 TEMP 时不能裸抛：拿不到日志路径就退化为“日志写不进去”，
    # 结果框会提示无日志目录，卸载本身继续。
    log = safe_log_path()
    silent = flag(args, 'S')
    if not silent:
        rc = ctypes.windll.user32.MessageBoxW(
            None,
            '确定卸载 WBOX？\n\n安装目录：%s\n用户自装插件会先备份到'
            ' %%LOCALAPPDATA%%\\WBOX。' % target,
            'WBOX 卸载', 0x24)      # MB_YESNO | MB_ICONQUESTION
        if rc != 6:                          # IDYES
            return 0
    log_line('卸载开始 target=%s task=%s（来源：%s）' % (target, task, TARGET_SOURCE), log)
    issues = []
    info = {}
    state = uninstall(target, task, log, issues, info)
    if state in (UNINSTALL_DONE, UNINSTALL_DEFERRED, UNINSTALL_INCOMPLETE):
        if not remove_user_autostart(target, log):
            issues.append('未能确认所有已加载用户的开机自启项已清理（详见日志）')
            log_line('注意：未能确认所有已加载用户的开机自启项都已清理；'
                     '如仍有残留，请登录相应用户后关闭 WBOX 自启。', log)
    state = finalize_state(state, issues, info)
    if state == UNINSTALL_DONE:
        log_line('卸载完成', log)
    elif state == UNINSTALL_DEFERRED:
        log_line('安装目录将在卸载进程退出后自动删除', log)
    elif state == UNINSTALL_INCOMPLETE:
        log_line('卸载未完全完成：%s' % '；'.join(issues), log)
    else:
        log_line('卸载未完成', log)
    if not silent:
        top = 0x40000 | 0x10000          # MB_TOPMOST | MB_SETFOREGROUND
        text, icon = uninstall_message(
            state, target, log, issues,
            files_deferred=bool(info.get('files_deferred')),
            files_unsupported=bool(info.get('files_unsupported')))
        ctypes.windll.user32.MessageBoxW(None, text, 'WBOX 卸载',
                                         icon | top)
    return uninstall_rc(state)