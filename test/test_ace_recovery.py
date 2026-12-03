# -*- coding: utf-8 -*-
"""ACE v2.2.1 回归：限速状态崩溃恢复 + 提权标记每局自愈。

用法：python test\\test_ace_recovery.py
"""
import importlib
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'app', 'plugins'))

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


class Ctx(object):
    def __init__(self, state=None):
        self.state = dict(state or {})
        self.logs = []

    def read_state(self, key, default=None):
        return self.state.get(key, default)

    def write_state(self, key, obj):
        self.state[key] = obj

    def log(self, m):
        self.logs.append(str(m))

    def import_core(self, name):
        return FAKE_CORE

    def session(self):
        class S(object):
            state = 'active'
        return S()


class FakeCore(object):
    IO_HINTS = {0: 'very-low'}

    def __init__(self):
        self.restored = []
        self.throttled = []

    def enable_debug_privilege(self):
        return True

    def throttle_process(self, pid, hint, bind):
        self.throttled.append(pid)
        return (True, 'CPU=空闲')

    def restore_process(self, pid):
        self.restored.append(pid)
        return True

    def priority_class(self, pid):
        return (0, '空闲')

    def io_priority(self, pid):
        return 0


FAKE_CORE = FakeCore()


def new_plugin(state=None):
    ace = importlib.import_module('ace.plugin')
    ctx = Ctx(state)
    p = ace.Plugin(ctx)
    p._core_mod = FAKE_CORE
    return p, ctx


def main():
    ace = importlib.import_module('ace.plugin')

    # [1] on_load 读取崩溃遗留快照
    state = {'ace_throttled_recovery': {
        'version': 1,
        'items': [{'pid': 7001, 'name': 'sguard64.exe', 'at': 1000.0},
                  {'pid': 7002, 'name': 'sguardsvc64.exe', 'at': 1000.0}]}}
    p, ctx = new_plugin(state)
    p.on_load()
    check(set(p._pending_recovery) == {7001, 7002},
          'on_load 读出遗留限速 pid（%s）' % sorted(p._pending_recovery))

    # [2] _apply_recovery：校验身份，只还原仍存活且名字匹配的
    procs = {7001: 'sguard64.exe',        # 匹配 -> 还原
             7002: 'explorer.exe'}        # PID 被复用 -> 不碰
    FAKE_CORE.restored = []
    p._apply_recovery(procs)
    check(FAKE_CORE.restored == [7001],
          '只还原身份匹配 pid，PID 复用不误杀（%s）' % FAKE_CORE.restored)
    check(not p._pending_recovery, '恢复队列已清空')

    # [3] 限速成功即落盘
    p2, ctx2 = new_plugin()
    p2.throttled.add(8001)
    p2.throttled_names[8001] = 'sguard64.exe'
    p2._persist_throttled()
    rec = ctx2.state.get('ace_throttled_recovery') or {}
    items = rec.get('items') or []
    check(len(items) == 1 and items[0]['pid'] == 8001
          and items[0]['name'] == 'sguard64.exe',
          '限速后落盘 pid+name（%s）' % items)

    # [4] 正常还原后清空快照
    p2.throttled.clear()
    p2.throttled_names.clear()
    p2._persist_throttled()
    rec2 = ctx2.state.get('ace_throttled_recovery') or {}
    check(not (rec2.get('items')), '还原后清空快照（避免下次误还原）')

    # [5] priv_noted 每局重置
    p3, ctx3 = new_plugin()
    p3.priv_noted = True
    class Tick(object):
        pass
    p3.on_session_start(Tick())
    check(p3.priv_noted is False, '新会话重置 priv_noted（提权可自愈）')

    print('')
    if FAILS:
        print('FAILED %d 项：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
