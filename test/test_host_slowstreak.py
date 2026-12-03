# -*- coding: utf-8 -*-
"""plugin_host v2.13.1 回归：慢钩子按钩子独立计数 + state_dirty 即时落盘。

场景来自 plugins_state.json：afterburner 的 on_session_close 慢 20+ 次，
但每轮 on_tick 都很快，旧代码的全局 streak 被 on_tick 清零 -> 永不降级。
用法：python test\\test_host_slowstreak.py
"""
import os
import shutil
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
import plugin_host  # noqa: E402

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def main():
    base = tempfile.mkdtemp(prefix='abg_streak_')
    try:
        host = plugin_host.PluginHost(base, log_func=lambda m: None)
        host.state_heartbeat_sec = 9999   # 拉长心跳，确保只有 dirty 才写盘
        entry = plugin_host.RegistryEntry()
        entry.id = 'fake'
        entry.version = '1.0'
        entry.api = host.api
        entry.status = plugin_host.STATUS_OK
        entry.plugin = object()   # _call_hook 只要求 plugin 非 None
        host.registry.append(entry)

        # [1] 低频钩子慢 3 次，中间穿插大量快速 on_tick -> 仍要降级
        for i in range(3):
            host._record_timing(entry, 'on_session_close', 15.0)
            # 每轮慢之后来 5 次快速 on_tick（模拟真实守护节奏）
            for _ in range(5):
                host._record_timing(entry, 'on_tick', 0.01)
        check(entry.status == plugin_host.STATUS_DEGRADED,
              '低频钩子慢 3 次（穿插快速 on_tick）仍降级（status=%s）'
              % entry.status)
        st = entry.hook_stats['on_session_close']
        check(st['slow_streak'] == 3,
              'on_session_close 独立 streak=3（%d）' % st['slow_streak'])
        check(entry.degraded_hook == 'on_session_close',
              '记录触发降级的钩子（%s）' % entry.degraded_hook)

        # [2] 快速 on_tick 不该解除由 on_session_close 造成的降级
        for _ in range(10):
            host._record_timing(entry, 'on_tick', 0.01)
        check(entry.status == plugin_host.STATUS_DEGRADED,
              '快速 on_tick 不解除其它钩子的降级（status=%s）' % entry.status)

        # [3] 同一个钩子恢复才解除（真实流程：_record_timing + _record_ok）
        host._record_timing(entry, 'on_session_close', 0.01)
        host._record_ok(entry, 'on_session_close', 0.01)
        check(entry.status == plugin_host.STATUS_OK,
              '降级钩子恢复后回到 ok（status=%s）' % entry.status)

        # [4] state_dirty 即时落盘：慢事件后不靠 30s 心跳也应写盘
        host.state_file = os.path.join(base, 'plugins_state.json')
        host._state_sig = None
        host._state_at = 0.0
        host.state_dirty = False
        host.write_state_file(force=True)     # 首次基线
        mtime0 = os.path.getmtime(host.state_file)
        time.sleep(0.02)
        host._record_timing(entry, 'on_exit', 12.0)
        check(host.state_dirty is True, '慢事件置 state_dirty=True')
        # 不 force，且远未到心跳窗口：dirty 应触发写盘
        wrote = host.write_state_file(force=False)
        check(wrote is True, 'state_dirty 触发即时落盘（返回 True）')

        # [5] slow_count TTL 过滤：超时的慢事件不计入
        entry.hook_stats['old'] = {'runs': 1, 'last': 9.0, 'max': 9.0,
                                   'slow': 5, 'slow_at': time.time() - 99999,
                                   'last_at': time.time() - 99999,
                                   'slow_streak': 0}
        d = entry.to_state_dict()
        # on_session_close 有 1 次慢（last 0.01 之后）+ on_exit 1 次 = 至少含新的
        check(d['slow_count'] < 6,
              '过期慢事件被 TTL 过滤（slow_count=%d，未含旧的 5 次）'
              % d['slow_count'])
    finally:
        shutil.rmtree(base, ignore_errors=True)

    print('')
    if FAILS:
        print('FAILED %d 项：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
