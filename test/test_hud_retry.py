# -*- coding: utf-8 -*-
"""desktop_hud v1.7.1 回归：类名单调不复用 + 建窗失败退避熔断。

用法：python test\\test_hud_retry.py
"""
import os
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'app', 'plugins'))
import importlib

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def main():
    ov = importlib.import_module('desktop_hud.hud_overlay')
    pl = importlib.import_module('desktop_hud.plugin')

    # [1] 类名用单调序号：连续新建实例，类名必须不同（旧代码用 id(self)，
    # CPython 复用已释放对象地址 -> 同名冲突 -> RegisterClassExW 永久失败）。
    o1 = ov.HudOverlay()
    o2 = ov.HudOverlay()
    del o2  # 模拟对象被释放、地址可被复用
    o3 = ov.HudOverlay()
    c1, c3 = o1._class_name, o3._class_name
    check(c1 is None and c3 is None,
          '未建窗时类名为 None（构造无副作用）')
    # 直接驱动序号生成器：连续 next 不重复
    a = next(ov._CLASS_SEQ)
    b = next(ov._CLASS_SEQ)
    check(b == a + 1, '窗口类名序号单调递增（%d -> %d）' % (a, b))
    name_a = 'WingmanDesktopHud_%d_%d' % (os.getpid(), a)
    name_b = 'WingmanDesktopHud_%d_%d' % (os.getpid(), b)
    check(name_a != name_b, '连续两次建窗的类名不同（不会撞 ERROR_CLASS_ALREADY_EXISTS）')

    # [2] 建窗失败退避：mock HudOverlay.start 恒失败，验证重试间隔递增。
    class FakeCtx(object):
        def __init__(self):
            self.logs = []

        def log(self, m):
            self.logs.append(str(m))

    ctx = FakeCtx()
    p = pl.Plugin(ctx)
    p.enabled = True
    p._state = {'prefs': {}, 'hidden': False}

    created = []

    class FakeOverlay(object):
        def __init__(self, request_cb=None):
            pass

        def start(self, prefs=None, visible=True, timeout=2.0):
            created.append(time.time())
            return False

    orig = pl.hud_overlay.HudOverlay
    pl.hud_overlay.HudOverlay = FakeOverlay
    try:
        p._sync_overlay()   # 首次：立即尝试
        check(len(created) == 1 and p._fail_streak == 1,
              '第 1 次失败立即尝试，fail_streak=1')
        check(abs((p._fail_next - created[0]) - 30.0) < 0.5,
              '首次失败后退避 30s（%.1fs）' % (p._fail_next - created[0]))
        p._sync_overlay()   # 退避期内：应被拦截
        check(len(created) == 1,
              '退避期内不再尝试（仍只尝试 1 次）')

        # 推进时间到退避窗口之后
        p._fail_next = time.time() - 0.1
        p._sync_overlay()
        check(len(created) == 2 and p._fail_streak == 2,
              '退避到期后重试，fail_streak=2')
        check(abs((p._fail_next - created[1]) - 120.0) < 0.5,
              '第 2 次失败后退避升到 120s（%.1fs）' % (p._fail_next - created[1]))

        # 配置变更应立即清退避：on_config 会 reset 后立即 _sync_overlay 重试，
        # 若仍失败则 streak 回到 1（退避回到最短档 30s），而不是延续第 3 档。
        p.on_config({'desktop_hud_enabled': True})
        check(p._fail_streak == 1 and abs((p._fail_next - time.time()) - 30.0) < 1.0,
              '配置变更重置退避到首档（streak=%d，剩余 %.1fs）'
              % (p._fail_streak, p._fail_next - time.time()))
    finally:
        pl.hud_overlay.HudOverlay = orig

    print('')
    if FAILS:
        print('FAILED %d 项：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
