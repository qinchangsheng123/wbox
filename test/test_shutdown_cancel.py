# -*- coding: utf-8 -*-
"""回归测试（第二轮修复）：shutdown_bin 取消关机后，在飞的清理线程必须作废。

验证：
1. epoch 未变（正常关机）→ 正常落盘 + 发 CLEAN_OK。
2. epoch 已变（关机取消）→ 不调用 empty_recycle_bin、不写 state、不发事件，
   且 evt.set() 让等待者放行。
3. 清理途中取消（第二次校验）同样作废。
"""
import os
import sys
import threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'app', 'plugins'))

import importlib
sb = importlib.import_module('shutdown_bin.plugin')

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


class Ctx(object):
    def __init__(self):
        self.states = []
        self.events = []
        self.logs = []
        self.id = 'shutdown_bin'

    def log(self, m):
        self.logs.append(m)

    def write_state(self, name, rec):
        self.states.append((name, rec))

    def set_status(self, s):
        pass

    def import_core(self, name):
        ev = type('EV', (), {'emit': lambda *a, **k: None})
        return ev

    def spawn(self, fn, *a, **k):
        return threading.Thread(target=fn, args=a)


def make_plugin():
    ctx = Ctx()
    p = sb.Plugin(ctx)
    return p, ctx


def test_normal():
    print('[1] 正常关机：落盘 + 发事件')
    p, ctx = make_plugin()
    orig_q = sb.query_recycle_bin
    orig_e = sb.empty_recycle_bin
    sb.query_recycle_bin = lambda: (3, 1024)
    sb.empty_recycle_bin = lambda: 0
    try:
        evt = threading.Event()
        p._clean_worker(evt, False, None, p._clean_epoch)
        check(len(ctx.states) == 1 and ctx.states[0][1]['items'] == 3,
              '正常关机写入 last_clean，items=3')
        check(evt.is_set(), '正常关机 evt 置位')
    finally:
        sb.query_recycle_bin = orig_q
        sb.empty_recycle_bin = orig_e


def test_cancelled_before_clean():
    print('[2] 取消关机（清空前）：不落盘/不事件/不清回收站')
    p, ctx = make_plugin()
    called = {'empty': False}
    orig_q = sb.query_recycle_bin
    orig_e = sb.empty_recycle_bin
    sb.empty_recycle_bin = lambda: (called.__setitem__('empty', True), 0)[1]
    sb.query_recycle_bin = lambda: (3, 1024)
    try:
        evt = threading.Event()
        # 模拟取消：epoch 已递增
        p._clean_epoch += 1
        p._clean_worker(evt, False, None, 0)   # worker 持有旧 epoch
        check(not called['empty'], '取消后未调用 empty_recycle_bin')
        check(len(ctx.states) == 0, '取消后未写 state')
        check(not any('CLEAN' in str(e) for e in ctx.events), '取消后未发清理事件')
        check(evt.is_set(), '取消后 evt 仍置位（等待者放行）')
        check(any('作废' in m for m in ctx.logs), '记录了作废日志')
    finally:
        sb.query_recycle_bin = orig_q
        sb.empty_recycle_bin = orig_e


def test_cancelled_during_clean():
    print('[3] 清理途中取消：第二次校验作废')
    p, ctx = make_plugin()
    orig_q = sb.query_recycle_bin
    orig_e = sb.empty_recycle_bin
    sb.query_recycle_bin = lambda: (3, 1024)

    def empty_then_cancel():
        p._clean_epoch += 1   # 在清空瞬间收到取消
        return 0
    sb.empty_recycle_bin = empty_then_cancel
    try:
        evt = threading.Event()
        p._clean_worker(evt, False, None, 0)
        check(len(ctx.states) == 0, '清理途中取消不写 state')
        check(evt.is_set(), '清理途中取消 evt 置位')
        check(any('途中被取消' in m for m in ctx.logs), '记录了途中取消日志')
    finally:
        sb.query_recycle_bin = orig_q
        sb.empty_recycle_bin = orig_e


def main():
    test_normal()
    test_cancelled_before_clean()
    test_cancelled_during_clean()
    if FAILS:
        print('\nFAILED %d:' % len(FAILS))
        for f in FAILS:
            print('  - ' + f)
        sys.exit(1)
    print('\nALL PASS')


if __name__ == '__main__':
    main()
