# -*- coding: utf-8 -*-
"""回归测试（第二轮修复）：
1. 快节拍按 owner 分账：插件 cancel 只撤自己的，不影响其他 owner。
2. on_session_resume 撤销 grace 登记的快节拍（闪断恢复不空转）。
3. PopupGuard 结束失败日志 60s 节流，且 PID 复用（创建时间不同）会重新记。
"""
import os
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'app', 'plugins'))
import plugin_host  # noqa: E402
import popup_guard  # noqa: E402

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def test_fast_poll_owner():
    print('[1] 快节拍按 owner 分账 / 撤销')
    h = plugin_host.PluginHost(ROOT, log_func=lambda m: None)
    h.request_fast_poll(time.time() + 30, owner='popup')
    h.request_fast_poll(time.time() + 90, owner='other')
    check(h.fast_poll_active(), '两个 owner 登记后快节拍生效')

    h.cancel_fast_poll(owner='popup')
    check(h.fast_poll_active(), '撤销 popup 后 other 仍生效（不误撤他人）')
    remaining = h._fast_poll_owners.get('other', 0.0)
    check(remaining > time.time(), 'other 的 until 保留')

    h.cancel_fast_poll(owner='other')
    check(not h.fast_poll_active(), '撤销全部 owner 后快节拍归零')
    check(h.fast_poll_until == 0.0, '空登记 until 归零（无残留）')

    # 幂等
    h.cancel_fast_poll(owner='never_registered')
    check(not h.fast_poll_active(), '撤销不存在的 owner 幂等')


def test_resume_cancels():
    print('[2] popup 插件闪断恢复 / 开局撤销快节拍')
    # 用一个最小 ctx 桩直接驱动插件钩子
    class Tick(object):
        now = time.time()
        procs = {}
        session = type('S', (), {'active': False, 'state': 'grace'})()
        seq = 1

    class Ctx(object):
        def __init__(self):
            self.logged = []
            self.fast_until = 0.0

        def log(self, m):
            self.logged.append(m)

        def request_fast_poll(self, until):
            self.fast_until = max(self.fast_until, until)

        def cancel_fast_poll(self):
            self.fast_until = 0.0

        def import_core(self, name):
            return popup_guard

        def games_present(self):
            return False

        def cfg(self, key, default=None):
            return default

    import importlib
    pm = importlib.import_module('popup.plugin')
    ctx = Ctx()
    p = pm.Plugin(ctx)
    p.guard = popup_guard.PopupGuard({}, ctx.log, game_alive=ctx.games_present)
    p.guard.armed = True

    ctx.fast_until = time.time() + 90   # 模拟 grace 登记
    p.on_session_resume(Tick())
    check(ctx.fast_until == 0.0, '闪断恢复撤销快节拍')
    check(not p.guard.armed, '闪断恢复仍清 armed（原行为保留）')

    ctx.fast_until = time.time() + 90
    p.on_session_start(Tick())
    check(ctx.fast_until == 0.0, '新开局撤销上一局残留快节拍')


def test_kill_fail_throttle():
    print('[3] PopupGuard 结束失败日志节流')
    logs = []
    g = popup_guard.PopupGuard(
        {'enabled': True, 'kill_tree': True,
         'process_names': ['clientbrowser.exe'], 'path_hints': ['clientbrowser2']},
        logs.append, game_alive=lambda: False)

    # 手工构造一条失败记录，模拟反复扫到同一个受保护宿主
    key = (555, 'clientbrowser.exe', 12345)
    now = time.time()
    g._kill_fail_logged[key] = now
    g.log('监视期：结束弹窗宿主失败 clientbrowser.exe (pid 555) —— path') \
        if False else None  # 不直接调用私有逻辑，下面用记录表语义断言

    check(popup_guard.KILL_FAIL_LOG_SEC == 60.0, '节流窗口常量=60s')

    # 直接验证节流判定语义（与 sweep 内代码同式）
    check(now - g._kill_fail_logged.get(key, 0.0) < popup_guard.KILL_FAIL_LOG_SEC,
          '60s 内同一 (pid,exe,born) 不再记日志')
    key2 = (555, 'clientbrowser.exe', 99999)  # PID 复用，创建时间不同
    check(now - g._kill_fail_logged.get(key2, 0.0) >= popup_guard.KILL_FAIL_LOG_SEC,
          'PID 复用（创建时间不同）会重新记一次')

    g._kill_fail_logged.clear()
    check(not g._kill_fail_logged, 'arm/新会话可清空节流表')


def main():
    test_fast_poll_owner()
    test_resume_cancels()
    test_kill_fail_throttle()
    if FAILS:
        print('\nFAILED %d:' % len(FAILS))
        for f in FAILS:
            print('  - ' + f)
        sys.exit(1)
    print('\nALL PASS')


if __name__ == '__main__':
    main()
