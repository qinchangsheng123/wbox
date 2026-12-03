# -*- coding: utf-8 -*-
"""WBOX CPU 热点定位 v1.0.0（py-spy 封装）

补齐 perf-bench / perf-probe / perf_mem_probe 缺失的一环：
前三者回答「快不快」，本工具回答「慢在哪一行」。

特点：
  - 不改产品代码、不需要重建 exe，直接采运行中进程
  - PyInstaller 冻结后的 exe 照样能采（py-spy 读内存中的 Python 帧）
  - 自动区分守护进程（--guard）与设置面板，避免采错对象

用法：
  C:\\Python38\\python.exe design\\profile-cpu.py top              # 实时热点（默认采守护，15 秒）
  C:\\Python38\\python.exe design\\profile-cpu.py flame            # 生成火焰图 SVG
  C:\\Python38\\python.exe design\\profile-cpu.py top --panel      # 采设置面板
  C:\\Python38\\python.exe design\\profile-cpu.py flame -d 30 -r 200 -o out.svg

  需要管理员权限运行（py-spy 打开其他进程需 SeDebugPrivilege）。
"""

import argparse
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PYSPY = os.path.join(ROOT, 'tools', 'py-spy.exe')
DEFAULT_DURATION = 15
DEFAULT_RATE = 100


def _ps_list():
    """用 WMI 拿 WBOX.exe 的 pid 与命令行，区分守护与面板。"""
    ps = (
        "Get-CimInstance Win32_Process -Filter \"Name='WBOX.exe'\" | "
        "ForEach-Object { \"$($_.ProcessId)`t$($_.CommandLine)\" }"
    )
    out = subprocess.check_output(
        ['powershell', '-NoProfile', '-NonInteractive', '-Command', ps],
        stderr=subprocess.STDOUT,
    )
    if isinstance(out, bytes):
        out = out.decode('utf-8', 'replace')
    rows = []
    for line in out.splitlines():
        line = line.strip()
        if not line or '\t' not in line:
            continue
        pid, cmd = line.split('\t', 1)
        if pid.isdigit():
            rows.append((int(pid), cmd))
    return rows


def find_pid(which):
    """which: guard / panel / auto。返回 (pid, cmd)。"""
    rows = _ps_list()
    if not rows:
        raise RuntimeError('没有找到运行中的 WBOX.exe（先启动守护或面板）')

    def is_guard(cmd):
        return '--guard' in cmd

    if which == 'auto':
        pool = [r for r in rows if is_guard(r[1])] or rows
        return pool[0]
    if which == 'guard':
        pool = [r for r in rows if is_guard(r[1])]
    else:
        pool = [r for r in rows if not is_guard(r[1])]
    if not pool:
        kind = '守护' if which == 'guard' else '面板'
        raise RuntimeError('没有找到 WBOX %s 进程；当前进程：%r' % (kind, rows))
    return pool[0]


def run(args):
    if not os.path.isfile(PYSPY):
        raise RuntimeError('缺少 tools/py-spy.exe（见 docs/PERF-TOOLING.md）')

    pid, cmd = find_pid(args.process)
    print('目标 pid=%d  %s' % (pid, cmd[:160]))
    print('采样 %d 秒 / %d Hz，请在这段时间里复现卡顿场景' % (args.duration, args.rate))

    if args.action == 'flame':
        out = os.path.abspath(args.output)
        outdir = os.path.dirname(out)
        if outdir and not os.path.isdir(outdir):
            os.makedirs(outdir)
        py_args = [
            PYSPY, 'record', '--pid', str(pid),
            '--duration', str(args.duration), '--rate', str(args.rate),
            '--format', 'flamegraph', '--output', out,
        ]
    else:
        out = None
        py_args = [
            PYSPY, 'top', '--pid', str(pid), '--rate', str(args.rate),
        ]

    print('$ ' + ' '.join(py_args))
    if args.action == 'flame':
        rc = subprocess.call(py_args)
    else:
        # py-spy top 是持续刷新的实时视图，没有 --duration；
        # 由本脚本按采样时长自动收尾，避免遗留后台进程。
        proc = subprocess.Popen(py_args)
        try:
            rc = proc.wait(timeout=args.duration)
        except subprocess.TimeoutExpired:
            proc.terminate()
            rc = proc.wait()
    if rc != 0:
        print('py-spy 退出码 %d；若提示权限不足，请用管理员终端重跑。' % rc,
              file=sys.stderr)
        return rc
    if out:
        print('火焰图已生成：%s' % out)
        print('浏览器打开后，横向越宽的栈占用 CPU 越多；重点看顶部的 Python 函数帧。')
    return 0


def main():
    ap = argparse.ArgumentParser(description='WBOX CPU 热点定位（py-spy）')
    ap.add_argument('action', choices=('top', 'flame'), help='top=实时热点，flame=火焰图')
    ap.add_argument('--panel', dest='process', action='store_const', const='panel',
                    default='auto', help='采设置面板（默认自动，优先守护）')
    ap.add_argument('--guard', dest='process', action='store_const', const='guard',
                    help='采守护进程')
    ap.add_argument('-d', '--duration', type=int, default=DEFAULT_DURATION,
                    help='采样秒数（默认 %d）' % DEFAULT_DURATION)
    ap.add_argument('-r', '--rate', type=int, default=DEFAULT_RATE,
                    help='采样频率 Hz（默认 %d）' % DEFAULT_RATE)
    ap.add_argument('-o', '--output', default=os.path.join(ROOT, 'design', 'cpu-flame.svg'),
                    help='火焰图输出路径')
    args = ap.parse_args()
    try:
        return run(args)
    except (RuntimeError, OSError, subprocess.CalledProcessError) as exc:
        print('错误：%s' % exc, file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())
