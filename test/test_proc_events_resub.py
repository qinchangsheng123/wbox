# -*- coding: utf-8 -*-
"""proc_events v2.11.4 回归：断连 HRESULT 不再被当成 OSError 抛出、
失效 proxy 被跳过 Release、resub 路径有退避、_note_at 按 kind 隔离。

离线运行，不碰真实 WMI：所有 COM 调用点用 monkeypatch 替换。
用法：python test\\test_proc_events_resub.py
"""
import os
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'src'))
import proc_events as pe  # noqa: E402

FAILS = []


def check(cond, msg):
    print(('  ok   ' if cond else '  FAIL ') + msg)
    if not cond:
        FAILS.append(msg)


def main():
    # [1] restype 语义：c_long 接失败 HRESULT，返回整数而非抛 OSError。
    check(pe._HRESULT is not pe.ctypes.HRESULT,
          'COM 调用不再用 ctypes.HRESULT 作 restype（失败码不再自动抛 OSError）')
    check(pe._ULONG is pe.ctypes.c_ulong,
          'Release 用 c_ulong 接引用计数')

    # [2] _consume：Next 返回断连码 -> 立即 'resub'（不凑满 SUB_ERROR_LIMIT）。
    watcher = pe.ProcEventWatcher(lambda: {'cmd.exe'}, pe.make_wake_event())
    orig_call = pe._com_call
    calls = {'n': 0}

    def fake_call(iface, index, restype, argtypes, args):
        calls['n'] += 1
        if index == pe.IDX_ENUM_NEXT:
            return pe._HRESULT(0x800706BA).value   # RPC 服务器不可用
        return 0

    pe._com_call = fake_call
    try:
        t0 = time.time()
        result = watcher._consume('start', object())
        dt = time.time() - t0
    finally:
        pe._com_call = orig_call
    check(result == 'resub',
          'Next 返回 0x800706ba -> _consume 立即返回 resub（got %r）' % result)
    check(calls['n'] == 1,
          '断连时只调用一次 Next 就放弃，不空等 3 次（调用 %d 次）' % calls['n'])

    # [3] _run：resub 后走退避等待（记录 _stop.wait 的调用间隔）。
    waits = []
    orig_sub = pe.ProcEventWatcher._subscribe
    orig_consume = pe.ProcEventWatcher._consume

    def fake_sub(self, kind):
        return (object(), object())

    def fake_consume(self, kind, enum):
        return 'resub'

    w2 = pe.ProcEventWatcher(lambda: {'cmd.exe'}, pe.make_wake_event())
    orig_wait = w2._stop.wait
    stop_after = [3]

    def fake_wait(timeout=None):
        waits.append(timeout)
        stop_after[0] -= 1
        return stop_after[0] <= 0   # 第 3 次 wait 返回 True -> 线程退出

    pe.ProcEventWatcher._subscribe = fake_sub
    pe.ProcEventWatcher._consume = fake_consume
    w2._stop.wait = fake_wait
    # 跳过 CoInitialize/CoUninitialize（离线）
    orig_coinit = pe._ole32.CoInitializeEx
    orig_couninit = pe._ole32.CoUninitialize
    pe._ole32.CoInitializeEx = lambda *a: 0
    pe._ole32.CoUninitialize = lambda *a: 0
    try:
        w2._run('start')
    finally:
        pe.ProcEventWatcher._subscribe = orig_sub
        pe.ProcEventWatcher._consume = orig_consume
        w2._stop.wait = orig_wait
        pe._ole32.CoInitializeEx = orig_coinit
        pe._ole32.CoUninitialize = orig_couninit
    check(len(waits) >= 2,
          'resub 路径有退避等待（wait 调用 %d 次：%s）'
          % (len(waits), waits[:4]))
    check(all(isinstance(x, (int, float)) and x > 0 for x in waits),
          '每次退避都是正数秒（无零间隔忙等）：%s' % waits[:4])
    check(w2.resubscribes >= 2,
          '断连重建计数递增（resubscribes=%d）' % w2.resubscribes)

    # [4] _note_at 按 kind 隔离：一条线程的失败日志不被另一条抑制。
    w3 = pe.ProcEventWatcher(lambda: {'cmd.exe'}, pe.make_wake_event())
    w3._mark('start', False, 'err', hr=0x80041003, stage='ConnectServer')
    t_start = w3._note_at.get('start', 0.0)
    check(t_start > 0 and 'stop' not in w3._note_at,
          'start 失败只记 start 的时间戳，不初始化 stop（避免跨线程抑制）')
    w3._mark('stop', False, 'err', hr=0x80041003, stage='ConnectServer')
    check(w3._note_at.get('stop', 0.0) > 0,
          'stop 失败独立记时间戳（不受 start 影响）')

    print('')
    if FAILS:
        print('FAILED %d 项：%s' % (len(FAILS), FAILS))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
