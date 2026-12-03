# -*- coding: utf-8 -*-
"""设置页打开不卡顿（v2.19.4）离线回归。

背景（用户反馈）：正式版「打开设置会顿一下」，开机后第一次更明显。
实测两个来源，各对应一组断言：

  1. other_mode_guard() 调 read_status_detail(deadline_ms=120)：另一模式的管道
     不存在时，旧实现会把 120 ms 预算睡满才返回 not_running。而 guard_snapshot()
     是在 Tk 主线程上被调用的——打开设置同步读一次、页面开着每 2 秒再读一次。
     实测单次 128 ms，合起来「点一下卡 250 ms、之后每 2 秒卡一次」。
     → read_status_detail(retry_missing=False) 必须立刻返回原因。

  2. 管道读最长等 400 ms（守护忙时：开机首启、刚点启停）。即便 120 ms 修好，
     这次等待也不该落在 UI 线程上。
     → 快照改后台线程采样，主线程只读缓存；把快照桩成 250 ms 后，
       打开设置仍然必须是「几十毫秒级」，且慢调用只能出现在工作线程里。

入口：C:\\Python38\\python.exe test\\test_panel_async_snapshot.py
"""
import json
import os
import sys
import tempfile
import threading
import time
import tkinter as tk

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, 'src'))

TMP = tempfile.mkdtemp(prefix='abg_snap_')
PLUGINS = os.path.join(TMP, 'plugins')
CFG_PATH = os.path.join(TMP, 'config.json')
os.makedirs(PLUGINS)
for _name in ('icon-light.ico', 'icon-dark.ico'):
    _src = os.path.join(ROOT, 'app', _name)
    if os.path.isfile(_src):
        import shutil
        shutil.copy(_src, os.path.join(TMP, _name))

with open(CFG_PATH, 'w', encoding='utf-8') as f:
    json.dump({'ui_skin': 'plain', 'ui_appearance': 'light'}, f)

os.environ['ABG_BASE'] = TMP
sys.modules.pop('settings_gui', None)

import guard_beat  # noqa: E402
import panel_state  # noqa: E402
import runtime_mode  # noqa: E402
import settings_gui as sg  # noqa: E402

sg.enable_dpi_awareness()

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def ms(t0):
    return (time.perf_counter() - t0) * 1000.0


SNAP = {'running': True, 'state': '运行中 · 空闲待命', 'events': '事件驱动',
        'plugins': '全部正常', 'note': '', 'reason': '', 'other_mode': False}


def main():
    print('[1] 管道不存在时快速失败，不空转预算')
    t0 = time.perf_counter()
    st, why = guard_beat.read_status_detail(
        r'\\.\pipe\WBOX_NoSuchPipe_v2194', deadline_ms=120,
        retry_missing=False)
    dt = ms(t0)
    check(st is None and why == 'not_running',
          '原因为 not_running（拿到 %r）' % (why,))
    check(dt < 30, '立刻返回：%.1f ms（旧实现要睡满 120 ms）' % dt)

    t0 = time.perf_counter()
    budget_st, budget_why = guard_beat.read_status_detail(
        r'\\.\pipe\WBOX_NoSuchPipe_v2194', deadline_ms=120)
    budget_ms = ms(t0)
    check(budget_why == 'not_running' and budget_ms >= 100,
          '默认路径仍保启动竞态重试：%.1f ms' % budget_ms)

    print('[2] other_mode_guard 走快速路径')
    real_pipe = runtime_mode.other_pipe_name
    runtime_mode.other_pipe_name = lambda: r'\\.\pipe\WBOX_NoSuchPipe_v2194'
    try:
        t0 = time.perf_counter()
        res = panel_state.other_mode_guard()
        dt = ms(t0)
    finally:
        runtime_mode.other_pipe_name = real_pipe
    check(res is None, '另一模式没在跑时返回 None（拿到 %r）' % (res,))
    check(dt < 30, '探测不拖时间：%.1f ms' % dt)

    print('[3] 慢快照不许卡打开设置')
    calls = []

    def slow_snap(probe=False):
        # 模拟守护忙：一拍 250 ms（生产上限是 400 ms 预算）
        calls.append(threading.current_thread().name)
        time.sleep(0.25)
        return dict(SNAP)

    sg.guard_snapshot = slow_snap
    root = tk.Tk()
    root.attributes('-alpha', 0.0)
    app = sg.App(root, probe=True, dpi_override=96, async_snap=True)
    root.update()
    try:
        # 等后台第一拍（首帧快照）
        deadline = time.time() + 3
        while app._snap is None and time.time() < deadline:
            time.sleep(0.02)
        check(app._snap is not None, '后台线程已采到首帧快照')
        check(bool(calls) and all(n != threading.main_thread().name
                                  for n in calls),
              '快照只在工作线程里跑（线程：%s）' % (sorted(set(calls)),))

        t0 = time.perf_counter()
        app.toggle_pane()
        root.update_idletasks()
        root.update()
        dt = ms(t0)
        check(dt < 150, '打开设置耗时不包含 250 ms 慢读：%.1f ms' % dt)

        txt = [w.cget('text') for w in sg.walk(app.main)
               if isinstance(w, tk.Label)]
        check('运行中 · 空闲待命' in txt, '设置页显示缓存里的守护状态')
        check('读取中…' not in txt, '快照就绪后不留占位文字')
    finally:
        app._snap_shutdown()
        try:
            root.destroy()
        except Exception:
            pass

    print('')
    if FAILS:
        print('FAILED %d：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
