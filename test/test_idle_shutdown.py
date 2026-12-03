# -*- coding: utf-8 -*-
"""idle_shutdown 插件离线回归：判据、时间窗、取消、NAS、关机回退。

不碰真实系统：_sample_system / _request_shutdown / _abort_shutdown / _shutdown_nas
全部换成替身；只验证插件状态机与调用顺序。
"""
import copy
import importlib.util
import os
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
BASE = os.path.dirname(HERE)
SRC = os.path.join(BASE, 'src')
if SRC not in sys.path:
    sys.path.insert(0, SRC)
import plugin_api  # noqa: E402

PLUGIN_DIR = os.path.join(BASE, 'app', 'plugins', 'idle_shutdown')
SPEC = importlib.util.spec_from_file_location(
    'idle_shutdown_plugin_test', os.path.join(PLUGIN_DIR, 'plugin.py'))
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)

BASE_CFG = {
    'idle_shutdown_enabled': True,
    'idle_shutdown': {
        'window': 'always', 'idle_min': 10, 'poll_sec': 5, 'grace_sec': 60,
        'cpu_max': 8.0, 'require_activity': True, 'require_idle_input': True,
        'watch_workbuddy': True, 'watch_qoder': True, 'nas_shutdown': False,
        'dry_run': False,
        'legacy_stop_dir': os.path.join(tempfile.gettempdir(), 'no_such_legacy_dir'),
        'nas_helper': os.path.join(tempfile.gettempdir(), 'no_such_helper.py'),
        'shutdown_reason': 'test',
    },
}


class FakeCtx(object):
    def __init__(self, cfg, data_dir, defer=()):
        self.cfg_data = copy.deepcopy(cfg)
        self.data_dir = data_dir
        self.logs = []
        self.statuses = []
        self.defer = set(defer)
        self.queue = []

    def cfg(self, path, default=None):
        cur = self.cfg_data
        for part in str(path).split('.'):
            if not isinstance(cur, dict) or part not in cur:
                return default
            cur = cur[part]
        return cur

    def set_cfg(self, path, value):
        parts = str(path).split('.')
        cur = self.cfg_data
        for part in parts[:-1]:
            cur = cur.setdefault(part, {})
        cur[parts[-1]] = value
        return True

    def log(self, msg):
        self.logs.append(msg)

    def set_status(self, text, level='ok'):
        self.statuses.append(text)

    def spawn(self, fn, *args, **kwargs):
        if fn.__name__ in self.defer:
            self.queue.append((fn, args, kwargs))
            return None
        return fn(*args, **kwargs)

    def drain(self):
        while self.queue:
            fn, args, kwargs = self.queue.pop(0)
            fn(*args, **kwargs)


def make(cfg=None, defer=()):
    tmp = tempfile.mkdtemp(prefix='idle_shutdown_test_')
    ctx = FakeCtx(cfg or BASE_CFG, tmp, defer=defer)
    p = mod.Plugin(ctx)
    p.on_config(ctx.cfg_data)
    p.on_load()
    return p, ctx, tmp


def tick(p, seq, now):
    return plugin_api.Tick(seq=seq, now=now, procs={}, names=set(), games=[],
                           session=plugin_api.SessionView())


def run_test(name, fn):
    saved = {k: getattr(mod, k) for k in
             ('_now_local', '_sample_system', '_request_shutdown',
              '_abort_shutdown', '_shutdown_nas')}
    try:
        fn()
        print('  ok   %s' % name)
    finally:
        for key, value in saved.items():
            setattr(mod, key, value)


def test_window_outside():
    p, ctx, _ = make()
    mod._now_local = lambda: time.strptime('2026-11-25 18:00', '%Y-%m-%d %H:%M')
    mod._request_shutdown = lambda *a, **k: (_ for _ in ()).throw(
        AssertionError('窗口外不许关机'))
    sample = {'busy': False, 'detail': 'stub'}
    mod._sample_system = lambda cfg: dict(sample)
    cfg = copy.deepcopy(BASE_CFG)
    cfg['idle_shutdown']['window'] = 'night'
    p, ctx, _ = make(cfg)
    for i in range(4):
        p.on_tick(tick(p, i + 1, i * 100.0))
    assert '窗口外待命' in ctx.statuses[-1]
    assert not ctx.queue


def test_idle_threshold_and_one_shot():
    p, ctx, _ = make()
    mod._now_local = lambda: time.strptime('2026-11-26 01:00', '%Y-%m-%d %H:%M')
    calls = []
    mod._request_shutdown = lambda grace, reason: (
        calls.append((grace, reason)) or (True, 'stub'))
    states = iter([
        {'busy': True, 'detail': 'busy1'},
        {'busy': True, 'detail': 'busy2'},
    ])
    mod._sample_system = lambda cfg: dict(next(states))
    for seq, now in enumerate((0, 5), 1):
        p.on_tick(tick(p, seq, now))
    mod._sample_system = lambda cfg: {'busy': False, 'detail': 'idle'}
    for seq, now in enumerate((10, 610, 615), 3):
        p.on_tick(tick(p, seq, now))
    assert len(calls) == 1, calls
    assert calls[0][0] == 60
    # 已在倒计时中，后续 tick 不重复发起
    for seq, now in enumerate((620, 700, 800), 10):
        p.on_tick(tick(p, seq, now))
    assert len(calls) == 1


def test_require_activity_gate():
    p, ctx, _ = make()
    mod._now_local = lambda: time.strptime('2026-11-26 01:00', '%Y-%m-%d %H:%M')
    requests = []
    mod._request_shutdown = lambda grace, reason: (
        requests.append(1) or (True, 'stub'))
    mod._sample_system = lambda cfg: {'busy': False, 'detail': 'idle'}
    for seq, now in enumerate((0, 100, 700, 1400), 1):
        p.on_tick(tick(p, seq, now))
    assert not requests
    assert '未见任务' in ctx.statuses[-1]
    # 见到忙碌后，再静默满阈值即放行
    mod._sample_system = lambda cfg: {'busy': True, 'detail': 'busy'}
    p.on_tick(tick(p, 10, 1500))
    p.on_tick(tick(p, 11, 1505))
    mod._sample_system = lambda cfg: {'busy': False, 'detail': 'idle'}
    p.on_tick(tick(p, 12, 1510))
    p.on_tick(tick(p, 13, 2110))
    assert len(requests) == 1


def test_cancel_before_shutdown():
    cfg = copy.deepcopy(BASE_CFG)
    p, ctx, tmp = make(cfg, defer=('_do_shutdown',))
    mod._now_local = lambda: time.strptime('2026-11-26 01:00', '%Y-%m-%d %H:%M')
    calls, aborts = [], []
    mod._request_shutdown = lambda grace, reason: (
        calls.append(1) or (True, 'stub'))
    mod._abort_shutdown = lambda: aborts.append(1) or True
    mod._sample_system = lambda cfg: {'busy': True, 'detail': 'busy'}
    p.on_tick(tick(p, 1, 0))
    p.on_tick(tick(p, 2, 5))
    mod._sample_system = lambda cfg: {'busy': False, 'detail': 'idle'}
    p.on_tick(tick(p, 3, 10))
    p.on_tick(tick(p, 4, 610))
    assert p._pending is not None
    with open(os.path.join(tmp, 'stop.flag'), 'w', encoding='utf-8') as f:
        f.write('stop\n')
    p.on_tick(tick(p, 5, 615))
    ctx.drain()
    assert not calls, '已排队的关机线程必须被代次号拦下'
    assert aborts, '取消必须调用 AbortSystemShutdown / shutdown /a'
    assert p._phase == 'idle'
    assert '已取消' in ''.join(ctx.statuses)


def test_nas_and_dry_run():
    cfg = copy.deepcopy(BASE_CFG)
    cfg['idle_shutdown']['nas_shutdown'] = True
    cfg['idle_shutdown']['dry_run'] = True
    p, ctx, _ = make(cfg)
    mod._now_local = lambda: time.strptime('2026-11-26 01:00', '%Y-%m-%d %H:%M')
    order = []
    mod._shutdown_nas = lambda cfg: order.append('nas') or (True, 'ok')
    mod._request_shutdown = lambda grace, reason: (
        order.append('shutdown') or (True, 'stub'))
    mod._sample_system = lambda cfg: {'busy': True, 'detail': 'busy'}
    p.on_tick(tick(p, 1, 0))
    p.on_tick(tick(p, 2, 5))
    mod._sample_system = lambda cfg: {'busy': False, 'detail': 'idle'}
    p.on_tick(tick(p, 3, 10))
    p.on_tick(tick(p, 4, 610))
    assert order == ['nas'], order
    assert any('DRY-RUN' in line for line in ctx.logs)

    # NAS 失败不拦本机
    cfg['idle_shutdown']['dry_run'] = False
    p, ctx, _ = make(cfg)
    order = []
    mod._shutdown_nas = lambda cfg: order.append('nas') or (False, 'fail')
    mod._request_shutdown = lambda grace, reason: (
        order.append('shutdown') or (True, 'stub'))
    mod._sample_system = lambda cfg: {'busy': True, 'detail': 'busy'}
    p.on_tick(tick(p, 1, 0))
    p.on_tick(tick(p, 2, 5))
    mod._sample_system = lambda cfg: {'busy': False, 'detail': 'idle'}
    p.on_tick(tick(p, 3, 10))
    p.on_tick(tick(p, 4, 610))
    assert order == ['nas', 'shutdown'], order


def test_shutdown_fallback_no_window():
    calls = []

    class FakePopen(object):
        def __init__(self, *args, **kwargs):
            calls.append((args, kwargs))

    class FakeAdv(object):
        @staticmethod
        def InitiateSystemShutdownExW(*args):
            return False

    old_popen, old_dlls, old_priv = (mod.subprocess.Popen, mod._dlls,
                                     mod._enable_shutdown_privilege)
    try:
        mod.subprocess.Popen = FakePopen
        mod._dlls = lambda: {'a': FakeAdv, 'k': None, 'u': None}
        mod._enable_shutdown_privilege = lambda: True
        ok, how = mod._request_shutdown(45, 'reason')
        assert ok and calls
        kwargs = calls[0][1]
        assert kwargs.get('creationflags') & mod.CREATE_NO_WINDOW
        assert calls[0][0][0][:2] == ['shutdown', '/s']
    finally:
        mod.subprocess.Popen = old_popen
        mod._dlls = old_dlls
        mod._enable_shutdown_privilege = old_priv


def main():
    print('idle_shutdown 插件测试：')
    run_test('窗口外不关机', test_window_outside)
    run_test('静默阈值 + 只发起一次', test_idle_threshold_and_one_shot)
    run_test('未见到任务则不关机', test_require_activity_gate)
    run_test('stop.flag 阻止排队关机', test_cancel_before_shutdown)
    run_test('NAS 优先与 dry-run', test_nas_and_dry_run)
    run_test('shutdown.exe 回退不弹窗', test_shutdown_fallback_no_window)
    print('6/6 通过')
    return 0


if __name__ == '__main__':
    sys.exit(main())
