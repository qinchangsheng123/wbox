# -*- coding: utf-8 -*-
"""倒计时关闭回归测试（afterburner）。

红线：设置了 close_delay_sec > 0 时，退出游戏后必须"只申请一次倒计时 →
到点真正关闭"。旧代码每轮 now >= close_at 都重设 close_at=now+delay，
与内核 retry_close 的 grace_until 同基准，导致无限申请、永不关闭。

直接加载 app/plugins 下运行时插件（本次修复同步在独立仓库 + app 副本）。
用法：python test\\test_close_delay.py
"""
import importlib
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'app', 'plugins'))
import plugin_host  # noqa: E402

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def load_plugin(pkg, cls_name='Plugin', ctx=None):
    # 插件用 `from . import proc_util` 相对导入，必须按包加载
    mod = importlib.import_module(pkg + '.plugin')
    return getattr(mod, cls_name)(ctx)


class Ctx(object):
    """最小上下文：只用倒计时分支需要的 provider。"""

    def __init__(self, now):
        self.now = now
        self.retries = []
        self.logs = []
        self.closed = []

    def procs(self):
        return {}

    def retry_close(self, delay=2.0):
        self.retries.append(delay)
        return True

    def log(self, m):
        self.logs.append(str(m))


class Tick(object):
    def __init__(self, now):
        self.now = now
        self.seq = 1
        self.procs = {}
        self.names = []


def drive(pkg, label):
    print('[%s]' % label)
    ctx = Ctx(1000.0)
    plugin = load_plugin(pkg, cls_name='Plugin', ctx=ctx)
    plugin.close_delay = 3.0      # 3 秒倒计时
    plugin.close_at = 0.0
    plugin.close_noted = False
    if hasattr(plugin, 'pending_close'):
        plugin.pending_close = True   # 本局拉起过，才有东西要关
    # 关掉真实关闭动作，只记录"是否走到关闭"
    called = []
    plugin.close_owned = lambda procs: called.append(procs)

    # 第 1 轮：首次申请倒计时
    plugin.on_session_close(Tick(1000.0))
    check(len(ctx.retries) == 1 and abs(ctx.retries[0] - 3.0) < 1e-9,
          '%s 首轮只申请一次倒计时 retry_close(3)（%s）' % (label, ctx.retries))
    check(plugin.close_at == 1003.0,
          '%s close_at 定在 now+delay=1003（%s）' % (label, plugin.close_at))
    check(called == [], '%s 首轮不关闭' % label)

    # 内核按 grace_until=1003 在 1003 重发 close -> 应真正关闭，不再申请
    plugin.on_session_close(Tick(1003.0))
    check(len(ctx.retries) == 1,
          '%s 到点后不再申请倒计时（累计仍 1 次：%s）' % (label, ctx.retries))
    check(len(called) == 1,
          '%s 到点真正执行关闭（调用 %d 次）' % (label, len(called)))

    # resume 后 close_at 清零，下一局可重新申请
    plugin.on_session_resume(Tick(1004.0))
    check(plugin.close_at == 0.0,
          '%s resume 取消倒计时（close_at=%s）' % (label, plugin.close_at))


def main():
    drive('afterburner', 'afterburner')
    print('')
    if FAILS:
        print('FAILED %d 项：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
