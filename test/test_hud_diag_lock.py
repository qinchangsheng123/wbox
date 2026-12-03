# -*- coding: utf-8 -*-
"""回归测试（第二轮修复 BUG-D4）：desktop_hud 诊断字段读写锁一致。

验证：
1. status() / _diagnostics_lines() 能同时返回 gen/state/slow 字段，
   且各自取自写入时用的锁（不再混用 _sample_lock 读 gen/state）。
2. 采样线程并发发布诊断字段时，读侧反复调用不死锁、不抛异常，
   且读到的快照字段类型正确、自洽。
"""
import os
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
sys.path.insert(0, os.path.join(ROOT, 'app', 'plugins'))

from desktop_hud import hud_overlay as ho  # noqa: E402

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def test_snapshot_fields():
    print('[1] 诊断快照字段齐全且来自各自的锁')
    h = ho.HudOverlay()
    # 模拟写入：gen/state 在 _lock 下（与 _start_worker 一致）
    with h._lock:
        h._worker_gen = 7
        h._sampler_state = 'running'
        h._restart_pending = False
    # 采样组 + slow 在 _sample_lock 下（与 _sample_loop/_note_sample_cost 一致）
    with h._sample_lock:
        h._sample_ms = 12.5
        h._sample_at = time.time()
        h._sample_meta = {'reason': 'no-target'}
        h._backend_lines = ['cpu 10%', 'gpu 20%']
        h._slow_events = 3

    st = h.status()
    check(st['worker_gen'] == 7 and st['sampler_state'] == 'running',
          'status() 的 gen/state 正确（读 _lock）')
    check(st['slow_events'] == 3, 'status() 的 slow_events 正确（读 _sample_lock）')
    check(st['gpu_reason'] == 'no-target', 'status() 的 GPU 诊断正确')
    check(len(st['backend']) >= 1 and any('cpu' in x for x in st['backend']),
          'status()["backend"] 含采样线程发布的诊断行')

    lines = h._diagnostics_lines()
    joined = ' '.join(lines)
    check('gen=7' in joined and 'state=running' in joined,
          '_diagnostics_lines() 含正确的 gen/state')
    check('slow=3' in joined, '_diagnostics_lines() 含正确的 slow 计数')


def test_concurrent_no_deadlock():
    print('[2] 采样线程并发写 + 读侧反复调用：不死锁、不撕裂')
    h = ho.HudOverlay()
    err = []
    stop = threading.Event()

    def writer():
        try:
            i = 0
            while not stop.is_set():
                with h._sample_lock:
                    h._sample_ms = float(i % 50)
                    h._sample_at = time.time()
                    h._slow_events = i
                    h._backend_lines = ['line%d' % i]
                with h._lock:
                    h._worker_gen = i
                    h._sampler_state = 'running' if i % 2 else 'stopped'
                    h._restart_pending = bool(i % 3)
                i += 1
        except BaseException as e:
            err.append(e)

    t = threading.Thread(target=writer)
    t.daemon = True
    t.start()
    try:
        for _ in range(300):
            st = h.status()
            # 各组内部字段必须来自同一代：这里用 gen 与 backend 的奇偶一致性
            # 不做强绑定（两次取锁本就允许跨代），只校验类型与取值范围。
            assert isinstance(st['worker_gen'], int)
            assert st['sampler_state'] in ('idle', 'running', 'stopped',
                                           'orphan', 'failed')
            assert isinstance(st['slow_events'], int) and st['slow_events'] >= 0
            h._diagnostics_lines()
    except BaseException as e:
        err.append(e)
    finally:
        stop.set()
        t.join(2.0)

    check(not err, '并发读写 300 轮无异常/无死锁（%s）' % (err[:1] or 'ok'))
    check(not t.is_alive(), '写线程正常退出')


def main():
    test_snapshot_fields()
    test_concurrent_no_deadlock()
    if FAILS:
        print('\nFAILED %d:' % len(FAILS))
        for f in FAILS:
            print('  - ' + f)
        sys.exit(1)
    print('\nALL PASS')


if __name__ == '__main__':
    main()
