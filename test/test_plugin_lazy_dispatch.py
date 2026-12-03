# -*- coding: utf-8 -*-
"""插件按需分发回归（v2.19.3）。

插件实例照常加载（DEFAULT_CONFIG / GUI 元数据必需），但 host 在 on_config
时按 manifest.toggle 记生效开关，后续 on_tick 不再调用已关闭插件。

锁住的契约：
  1) toggle 为真 -> on_tick 正常分发；
  2) toggle 为假 -> on_tick 不调用，但 on_config / on_session_* / on_exit / 自检照常；
  3) 多 toggle 任一为假即视为禁用；
  4) 未收到 on_config 前按启用处理（构造期 load_all 早于 reload_config）；
  5) 配置从关切到开后，on_tick 恢复分发。
"""
import json
import os
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, 'src'))

import plugin_host

TMP = tempfile.mkdtemp(prefix='abg_lazy_dispatch_')
PLUGINS = os.path.join(TMP, 'plugins')


def write_plugin(pid, toggle):
    d = os.path.join(PLUGINS, pid)
    os.makedirs(d, exist_ok=True)
    manifest = {
        'id': pid, 'name': pid, 'version': '1.0.0', 'api': 1,
        'entry': 'plugin.py:Plugin', 'toggle': toggle,
        'enabled_by_default': True,
    }
    with open(os.path.join(d, 'plugin.json'), 'w', encoding='utf-8') as f:
        json.dump(manifest, f)
    with open(os.path.join(d, 'plugin.py'), 'w', encoding='utf-8') as f:
        f.write(
            'import plugin_api\n'
            'class Plugin(plugin_api.WBOXPlugin):\n'
            '    DEFAULT_CONFIG = {\n'
            '        "one_enabled": True,\n'
            '        "two_enabled": True,\n'
            '        "multi_enabled": True,\n'
            '        "multi_extra": True,\n'
            '    }\n'
            '    def on_config(self, cfg):\n'
            '        self.seen_config = True\n'
            '    def on_tick(self, tick):\n'
            '        self.tick_count = getattr(self, "tick_count", 0) + 1\n'
            '    def on_session_start(self, tick):\n'
            '        self.session_count = getattr(self, "session_count", 0) + 1\n'
            '    def on_exit(self, reason):\n'
            '        self.exit_count = getattr(self, "exit_count", 0) + 1\n'
            '    def on_self_test(self, out):\n'
            '        out.append("checked")\n'
        )


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)
    print('  OK -', msg)


def ticks(host, pid):
    e = host.entry_by_id(pid)
    return getattr(e.plugin, 'tick_count', 0)


def main():
    write_plugin('one', ['one_enabled'])
    write_plugin('two', ['two_enabled'])
    write_plugin('multi', ['multi_enabled', 'multi_extra'])

    log = []
    host = plugin_host.PluginHost(TMP, log_func=log.append, plugins_dir=PLUGINS)
    host.load_all(None, write_state=False)

    print('[1] on_config 前按启用处理')
    host.dispatch('on_tick', object())
    check(ticks(host, 'one') == 1, '首轮 tick 未被吞掉')
    check(ticks(host, 'two') == 1, '尚未收到配置时 two 也照常分发')

    print('[2] on_config 按 toggle 记生效开关')
    host.dispatch('on_config', {
        'one_enabled': False,
        'multi_extra': False,       # multi 两个 toggle 有一个假
    })
    host.dispatch('on_tick', object())
    check(ticks(host, 'one') == 1, 'one 关闭后 on_tick 不再调用')
    check(ticks(host, 'two') == 2, 'two 仍启用，on_tick 继续')
    check(ticks(host, 'multi') == 1, 'multi 多 toggle 一假即禁用')

    print('[3] 低频钩子仍全发')
    host.dispatch('on_session_start', object())
    host.dispatch('on_exit', 'test')
    one = host.entry_by_id('one').plugin
    check(getattr(one, 'session_count', 0) == 1, 'on_session_start 不被闸门截断')
    check(getattr(one, 'exit_count', 0) == 1, 'on_exit 清理钩子照常发')
    check(getattr(one, 'seen_config', False), 'on_config 已送达')
    out = []
    host.dispatch('on_self_test', out)
    check('checked' in out, '自检钩子照常发')

    print('[4] 关 -> 开切换后恢复分发')
    host.dispatch('on_config', {'one_enabled': True, 'multi_extra': True})
    host.dispatch('on_tick', object())
    check(ticks(host, 'one') == 2, 'one 重新启用后 on_tick 恢复')
    check(ticks(host, 'multi') == 2, 'multi 两个 toggle 全真后恢复')

    print('[5] 缺省值口径：插件 DEFAULT_CONFIG 打底')
    e = host.entry_by_id('one')
    check(plugin_host.PluginHost._entry_enabled(e, {}) is True,
          '空配置走 DEFAULT_CONFIG=True')
    check(plugin_host.PluginHost._entry_enabled(e, {'one_enabled': False}) is False,
          '显式 false 覆盖默认值 True')
    check(plugin_host.PluginHost._entry_enabled(e, {'one_enabled': True}) is True,
          '显式 true 启用')

    print('ALL OK')


if __name__ == '__main__':
    try:
        main()
    finally:
        shutil.rmtree(TMP, ignore_errors=True)
