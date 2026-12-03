# -*- coding: utf-8 -*-
"""v2.19.0 双模式核心：参数解析 / 对象命名 / 数据目录 / 权限口径 / 配置保护。

为什么单列一条：
  管理员模式与普通用户模式共用同一份代码，最容易出的事故是"看起来进了普通
  模式，实际还在碰安装目录 / Local\\ 对象 / 管理员专属配置"。这里守住四个
  不变量，全部离线、不写生产文件、不改注册表：

    1. `--mode` 缺省 admin、非法值明确报错，绝不静默猜；
    2. 普通模式的 mutex / 管道名带用户 SID，管理员模式与旧版逐字一致；
    3. 普通模式数据目录 = %LOCALAPPDATA%\\WBOX（WBOX_USER_DIR 可覆盖），
       面板在普通模式下绝不把 ABG_BASE 当数据目录；
    4. 管理员专属设置被集中置灰，守护侧 overlay 把危险动作强制成 False。

用法：C:\\Python38\\python.exe test\\test_mode_core.py
"""
import json
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SRC = os.path.join(ROOT, 'src')
sys.path.insert(0, SRC)

import plugin_host  # noqa: E402
import runtime_mode  # noqa: E402

PASSED, FAILED = [], []


def check(cond, msg):
    (PASSED if cond else FAILED).append(msg)
    print(('  ok   ' if cond else '  FAIL ') + msg)


def write_plugin(base, dirname, manifest, body=''):
    d = os.path.join(base, 'plugins', dirname)
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, 'plugin.json'), 'w', encoding='utf-8') as f:
        json.dump(manifest, f, ensure_ascii=False)
    with open(os.path.join(d, 'plugin.py'), 'w', encoding='utf-8') as f:
        f.write(body or ('import plugin_api\n\n\n'
                         'class Plugin(plugin_api.WBOXPlugin):\n'
                         '    DEFAULT_CONFIG = {%r: True}\n'
                         % (manifest['id'] + '_enabled')))
    return d


def manifest(pid, order, **over):
    m = {'id': pid, 'name': pid.upper(), 'version': '1.0.0', 'api': 1,
         'icon': 'dot', 'order': order, 'home': True,
         'toggle': [pid + '_enabled'], 'entry': 'plugin.py:Plugin'}
    m.update(over)
    return m


def run_py(code, extra_env=None):
    """在干净子进程里 import panel_env：模块常量在 import 时定死，必须重开。"""
    env = dict(os.environ)
    env['PYTHONIOENCODING'] = 'utf-8'
    env.update(extra_env or {})
    p = subprocess.run([sys.executable, '-c', code], cwd=ROOT, env=env,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       timeout=60)
    return p.returncode, (p.stdout or b'').decode('utf-8', 'replace')


def test_parse():
    print('[1] --mode 解析：缺省 admin、user/ADMIN 大小写、非法值明确报错')
    runtime_mode.reset_for_tests()
    mode, err = runtime_mode.parse_argv([])
    check(mode == 'admin' and err == '', '无参数 => admin（%r, %r）' % (mode, err))
    mode, err = runtime_mode.parse_argv(['--guard', '--mode=user'])
    check(mode == 'user' and err == '', '--mode=user => user')
    mode, err = runtime_mode.parse_argv(['--mode', 'USER'])
    check(mode == 'user' and err == '', '--mode USER（空格形式、大小写）=> user')
    mode, err = runtime_mode.parse_argv(['--mode=admin'])
    check(mode == 'admin' and err == '', '--mode=admin => admin')
    mode, err = runtime_mode.parse_argv(['--mode=robot'])
    check('未知运行模式' in err and mode == 'admin',
          '非法取值 => 明确错误、模式回落 admin 以便入口报错退出（%r）' % (err,))
    mode, err = runtime_mode.parse_argv(['--mode'])
    check('缺少取值' in err, '--mode 缺值 => 明确错误')

    err = runtime_mode.set_from_argv(['--mode=robot'])
    check(err != '' and runtime_mode.parse_error() == err,
          'set_from_argv 失败时保留 parse_error，入口能据它退出')
    err = runtime_mode.set_from_argv(['--mode=user'])
    check(err == '' and runtime_mode.get_mode() == 'user', 'set_from_argv 成功切 user')

    runtime_mode.reset_for_tests()
    old = sys.argv
    sys.argv = ['abg_main.py', '--mode=user']
    try:
        check(runtime_mode.get_mode() == 'user',
              '未显式 set 时 get_mode 按 argv 惰性解析（源码直跑/测试）')
    finally:
        sys.argv = old


def test_objects():
    print('[2] 命名对象：管理员沿用旧名，普通模式带 SID 且互不相同')
    runtime_mode.reset_for_tests()
    runtime_mode.set_mode('admin')
    a_mutex = runtime_mode.guard_mutex_name()
    a_panel = runtime_mode.panel_mutex_name()
    a_pipe = runtime_mode.pipe_name()
    check(a_mutex == 'Local\\WBOXSingleton',
          '管理员守护 mutex 与旧版逐字一致：%s' % a_mutex)
    check(a_panel == 'Local\\WBOXPanelSingleton', '管理员面板 mutex 不变')
    check(a_pipe == r'\\.\pipe\WBOXGuardBeat', '管理员心跳管道名不变')

    runtime_mode.set_mode('user')
    u_mutex = runtime_mode.guard_mutex_name()
    u_pipe = runtime_mode.pipe_name()
    sid = runtime_mode._sid_text()
    check(sid and u_mutex == 'Local\\WBOXSingleton_u_' + sid,
          '普通模式 mutex 带 SID：%s' % u_mutex)
    check(u_pipe == r'\\.\pipe\WBOXGuardBeat_u_' + sid,
          '普通模式管道带 SID：%s' % u_pipe)
    check(u_mutex != a_mutex and u_pipe != a_pipe,
          '同机两种模式的 mutex / 管道不重名')
    check(runtime_mode.other_pipe_name() == a_pipe,
          '普通模式能算出管理员模式管道名（仅用于提示另一模式在跑）')
    runtime_mode.set_mode('admin')
    check(runtime_mode.other_pipe_name() == u_pipe,
          '管理员模式能算出普通模式管道名')


def test_user_dir():
    print('[3] 数据目录：用户模式 %LOCALAPPDATA%\\WBOX，WBOX_USER_DIR 可覆盖')
    old_dir = os.environ.pop('WBOX_USER_DIR', None)
    old_local = os.environ.get('LOCALAPPDATA')
    try:
        os.environ['LOCALAPPDATA'] = r'C:\Users\demo\AppData\Local'
        os.environ.pop('WBOX_USER_DIR', None)
        check(runtime_mode.user_data_root()
              == r'C:\Users\demo\AppData\Local\WBOX',
              '默认目录 = %%LOCALAPPDATA%%\\WBOX：%s'
              % runtime_mode.user_data_root())
        os.environ['WBOX_USER_DIR'] = os.path.join(tempfile.gettempdir(),
                                                   'wbox_probe_dir')
        check(os.path.normcase(runtime_mode.user_data_root())
              == os.path.normcase(os.path.join(tempfile.gettempdir(),
                                               'wbox_probe_dir')),
              'WBOX_USER_DIR 覆盖生效')
    finally:
        os.environ.pop('WBOX_USER_DIR', None)
        if old_dir is not None:
            os.environ['WBOX_USER_DIR'] = old_dir
        if old_local is None:
            os.environ.pop('LOCALAPPDATA', None)
        else:
            os.environ['LOCALAPPDATA'] = old_local

    inst = tempfile.mkdtemp(prefix='wbox_inst_')
    user = tempfile.mkdtemp(prefix='wbox_user_')
    # 插件代码属于安装目录的只读资源：普通模式也只读加载，状态文件才在用户目录。
    os.makedirs(os.path.join(inst, 'plugins'), exist_ok=True)
    with open(os.path.join(inst, 'config.json'), 'w', encoding='utf-8') as f:
        json.dump({}, f)
    code = (
        'import json, os, sys\n'
        'sys.path.insert(0, %r)\n'
        'sys.argv = ["abg_main.py"]\n'
        'import runtime_mode, panel_env\n'
        'print("JSON=" + json.dumps({\n'
        '  "mode": runtime_mode.get_mode(),\n'
        '  "install": panel_env.INSTALL_BASE,\n'
        '  "data": panel_env.DATA_DIR,\n'
        '  "cfg": panel_env.CFG, "log": panel_env.LOG,\n'
        '  "pid": panel_env.PID_FILE, "stop": panel_env.STOP_FILE,\n'
        '  "selfcheck": panel_env.SELFCHECK, "plugins": panel_env.PLUGINS_DIR,\n'
        '  "state": panel_env.STATE_FILE,\n'
        '  "icon": panel_env.ICON_LIGHT}))\n') % (SRC,)
    env_base = {'ABG_BASE': inst, 'WBOX_USER_DIR': user,
                'PYTHONIOENCODING': 'utf-8'}
    old_env = dict(os.environ)
    try:
        os.environ.update(env_base)

        rc, out = run_py(code)
        check(rc == 0 and 'JSON=' in out,
              '子进程 import panel_env（管理员模式）成功 rc=%d %s'
              % (rc, out.strip()[:120]))
        admin = json.loads([l for l in out.splitlines()
                            if l.startswith('JSON=')][0][5:])
        check(os.path.normcase(admin['data']) == os.path.normcase(inst),
              '管理员模式 DATA_DIR = 安装目录')
        check(os.path.normcase(admin['cfg'])
              == os.path.normcase(os.path.join(inst, 'config.json')),
              '管理员模式 config 在安装目录')
        check(os.path.normcase(admin['icon'])
              == os.path.normcase(os.path.join(inst, 'icon-light.ico')),
              '只读图标仍从安装目录取')

        rc, out = run_py(code.replace('sys.argv = ["abg_main.py"]',
                                      'sys.argv = ["abg_main.py", "--mode=user"]'))
        check(rc == 0 and 'JSON=' in out,
              '子进程 import panel_env（普通模式）成功 rc=%d %s'
              % (rc, out.strip()[:120]))
        muser = json.loads([l for l in out.splitlines()
                            if l.startswith('JSON=')][0][5:])
        check(muser['mode'] == 'user', '子进程识别 --mode=user')
        check(os.path.normcase(muser['data']) == os.path.normcase(user),
              '普通模式 DATA_DIR = WBOX_USER_DIR（不碰 ABG_BASE）')
        for key, name in (('cfg', 'config.json'), ('log', 'guard.log'),
                          ('pid', 'guard.pid'), ('stop', 'stop.flag'),
                          ('selfcheck', 'settings_selfcheck.txt'),
                          ('state', 'plugins_state.json')):
            check(os.path.normcase(muser[key])
                  == os.path.normcase(os.path.join(user, name)),
                  '普通模式 %s 隔离在用户目录' % name)
        check(os.path.normcase(muser['plugins'])
              == os.path.normcase(os.path.join(inst, 'plugins')),
              '普通模式插件代码从安装目录只读加载（不复制到用户目录）')
        check(os.path.normcase(muser['install']) == os.path.normcase(inst),
              '普通模式 INSTALL_BASE 仍指向安装目录（只读资源）')
    finally:
        os.environ.clear()
        os.environ.update(old_env)


def test_guard_user_run():
    print('[5] 普通模式守护 run()：不申请 SeDebug，不加载管理员插件')
    inst = tempfile.mkdtemp(prefix='wbox_run_inst_')
    user = tempfile.mkdtemp(prefix='wbox_run_user_')
    with open(os.path.join(user, 'config.json'), 'w', encoding='utf-8') as f:
        json.dump({'poll_interval_sec': 0.2, 'poll_fast_sec': 0.1}, f)
    code = (
        'import json, os, sys, threading, time\n'
        'sys.path.insert(0, %r)\n'
        'import runtime_mode\n'
        'err = runtime_mode.set_from_argv(["--guard", "--mode=user"])\n'
        'import panel_env, guard_core\n'
        'assert err == "", err\n'
        'guard_core.BASE = panel_env.DATA_DIR\n'
        'guard_core.CONFIG_PATH = os.path.join(panel_env.DATA_DIR, "config.json")\n'
        'guard_core.LOG_PATH = os.path.join(panel_env.DATA_DIR, "guard.log")\n'
        'guard_core.PID_PATH = os.path.join(panel_env.DATA_DIR, "guard.pid")\n'
        'guard_core.STOP_PATH = os.path.join(panel_env.DATA_DIR, "stop.flag")\n'
        'logs = []\n'
        'guard_core.log = logs.append\n'
        'called = []\n'
        'def fake_debug():\n'
        '    called.append(1)\n'
        '    return True\n'
        'guard_core.enable_debug_privilege = fake_debug\n'
        'g = guard_core.Guard()\n'
        'g.reload_config()\n'
        'p = guard_core._beat_payload(g)\n'
        't = threading.Thread(target=g.run, daemon=True)\n'
        't.start()\n'
        'deadline = time.time() + 8\n'
        'while time.time() < deadline and g.tick_seq < 1:\n'
        '    time.sleep(0.1)\n'
        'time.sleep(0.3)\n'
        'alive = t.is_alive()\n'
        'with open(guard_core.STOP_PATH, "w", encoding="ascii") as f:\n'
        '    f.write("1")\n'
        't.join(8)\n'
        'print("RESULT=" + json.dumps({\n'
        '    "debug_called": len(called), "alive": alive,\n'
        '    "stopped": not t.is_alive(), "mode": runtime_mode.get_mode(),\n'
        '    "privileged": runtime_mode.privileged(),\n'
        '    "debug_state": guard_core.DEBUG_PRIVILEGE_STATE,\n'
        '    "payload_mode": p.get("mode"),\n'
        '    "payload_privileged": p.get("privileged"),\n'
        '    "plugins": [e.id for e in g.host.registry],\n'
        '    "logs": logs}))\n') % (SRC,)
    rc, out = run_py(code, {'ABG_BASE': inst, 'WBOX_USER_DIR': user})
    check(rc == 0 and 'RESULT=' in out,
          '子进程普通模式守护 run() 正常退出 rc=%d %s' % (rc, out.strip()[:160]))
    line = [ln for ln in out.splitlines() if ln.startswith('RESULT=')]
    if not line:
        return
    res = json.loads(line[0][7:])
    check(res['debug_called'] == 0,
          '普通模式 run() 一次也没调用 enable_debug_privilege（SeDebug）')
    check(res['debug_state'] is None,
          'DEBUG_PRIVILEGE_STATE 在普通模式下保持未设置')
    check(res['mode'] == 'user' and res['privileged'] is False,
          '实际模式/权限口径 = user / 非提权')
    check(res['payload_mode'] == 'user' and res['payload_privileged'] is False,
          '心跳负载声明 mode=user、privileged=false')
    check(any('SeDebugPrivilege' in m for m in res['logs']),
          '启动日志明确说明 SeDebug 不申请：%r'
          % ([m for m in res['logs'] if 'SeDebug' in m][:1],))
    check(res['stopped'], '写 stop.flag 后普通模式守护退出')


def test_privilege_and_overlay():
    print('[6] 权限口径：状态文案只看令牌；管理员专属设置集中置灰')
    check(runtime_mode.status_text(True) == '管理员模式',
          '令牌提权 => 管理员模式')
    check(runtime_mode.status_text(False) == '非管理员模式',
          '令牌未提权 => 非管理员模式（不按 --mode 猜）')
    runtime_mode.set_mode('user')
    check(runtime_mode.intent_text() == '普通用户模式',
          '启动模式文案区分意图：普通用户模式')
    check(runtime_mode.mode_notice(token_admin_value=False) != '',
          '普通模式给出人话说明（无权限时不伪造可用）')
    check(runtime_mode.privileged(token_admin_value=True) is False,
          '普通模式即使令牌是管理员也不启用管理员能力（数据/对象已按用户隔离）')
    ok, why = runtime_mode.setting_allowed('ace_cleanup.enabled',
                                           token_admin_value=True)
    check(ok is False and '普通用户模式' in why,
          '普通模式 ACE 设置不可写并写明原因：%r' % (why,))
    ok, why = runtime_mode.setting_allowed('afterburner_enabled',
                                           token_admin_value=True)
    check(ok is False and '普通用户模式' in why,
          '普通模式禁止小飞机联动（避免插件偷偷弹 UAC 启动）')
    ok, why = runtime_mode.setting_allowed('poll_interval_sec',
                                           token_admin_value=True)
    check(ok is True and why == '', '普通模式普通设置照常可写')

    runtime_mode.set_mode('admin')
    ok, why = runtime_mode.setting_allowed('ace_cleanup.enabled',
                                           token_admin_value=False)
    check(ok is False and '需要管理员权限' in why,
          '管理员模式但令牌未提权 => 写明需要管理员权限')
    ok, _why = runtime_mode.setting_allowed('ace_cleanup.enabled',
                                            token_admin_value=True)
    check(ok is True, '管理员模式 + 提权 => ACE 设置可写')

    cfg = {'ace_cleanup': {'enabled': True, 'dry_run': True},
           'ace_throttle': {'enabled': True, 'delay_sec': 1},
           'afterburner_enabled': True, 'force_close': True,
           'manage_rtss': True,
           'popup_guard': {'kill_tree': True, 'protect_names': ['qq.exe']},
           'poll_interval_sec': 2}
    runtime_mode.set_mode('user')
    out, notes = runtime_mode.apply_user_overlay(cfg)
    check(out['ace_cleanup']['enabled'] is False
          and out['ace_throttle']['enabled'] is False
          and out['afterburner_enabled'] is False
          and out['force_close'] is False and out['manage_rtss'] is False
          and out['popup_guard']['kill_tree'] is False,
          '普通模式 overlay 强制关闭 6 个管理员专属动作')
    check(out['popup_guard']['protect_names'] == ['qq.exe'],
          'overlay 绝不动保护名单（不降低保护强度）')
    check(cfg['ace_cleanup']['enabled'] is True,
          'overlay 返回新配置，不改原对象（回写用户文件的风险为零）')
    check(bool(notes), 'overlay 给出变更说明供日志记录：%r' % (notes,))

    runtime_mode.set_mode('admin')
    out, notes = runtime_mode.apply_user_overlay(cfg)
    check(out['ace_cleanup']['enabled'] is True and notes == [],
          '管理员模式 overlay 不改任何值')


def test_plugin_skip():
    print('[7] 插件：普通模式跳过 requires_admin，仍可见且不算加载失败')
    base = tempfile.mkdtemp(prefix='wbox_plug_')
    write_plugin(base, 'safe', manifest('safe', 10))
    write_plugin(base, 'adm', manifest('adm', 20, requires_admin=True))
    logs = []
    entries = plugin_host.load_registry(
        base, log_func=logs.append, mode='user')
    by_id = {e.id: e for e in entries}
    check(by_id['safe'].status == plugin_host.STATUS_OK,
          '普通插件照常加载（status=%s）' % by_id['safe'].status)
    check(by_id['adm'].status == plugin_host.STATUS_NEEDS_ADMIN,
          'requires_admin 插件状态 = needs_admin（%s）' % by_id['adm'].status)
    check(by_id['adm'].plugin is None,
          'requires_admin 插件在普通模式下根本没有 import（plugin=None）')
    check(by_id['adm'].status_label() == '需管理员，已跳过',
          '状态文案对用户是人话：%s' % by_id['adm'].status_label())
    check(any('需管理员' in m or 'needs_admin' in m for m in logs),
          '加载日志点名跳过的插件：%r' % (logs,))
    host = plugin_host.PluginHost(base, log_func=lambda m: None, mode='user')
    host.load_all(None, write_state=False)
    ids = [e['id'] for e in host.errors()]
    check('adm' not in ids,
          'errors() 不把主动跳过报成加载失败（errors=%r）' % (ids,))
    check([p.__class__.__name__ for p in host.plugins] == ['Plugin'],
          '宿主实际可用插件只有普通插件')

    entries = plugin_host.load_registry(
        base, log_func=lambda m: None, mode='admin')
    by_id = {e.id: e for e in entries}
    check(by_id['adm'].status == plugin_host.STATUS_OK
          and by_id['adm'].plugin is not None,
          '管理员模式下 requires_admin 插件照旧加载（无回归）')


def test_plugin_data_dir():
    print('[8] H2 插件运行期数据：用户模式在 DATA_DIR，管理员模式保持旧路径')
    inst = tempfile.mkdtemp(prefix='wbox_pdata_inst_')
    user = tempfile.mkdtemp(prefix='wbox_pdata_user_')
    write_plugin(inst, 'safe', manifest('safe', 10))
    plugins = os.path.join(inst, 'plugins')

    runtime_mode.set_mode('user')
    host = plugin_host.PluginHost(user, mode='user', plugins_dir=plugins)
    host.load_all(None, write_state=False)
    entry = host.entry_by_id('safe')
    expected = os.path.join(user, 'plugin_data', 'safe')
    check(entry is not None, '用户模式宿主加载安全插件')
    if entry is not None:
        check(os.path.normcase(plugin_host.plugin_data_dir(entry, user, 'user'))
              == os.path.normcase(expected),
              '统一解析函数：用户模式 => DATA_DIR\\plugin_data\\<id>（%s）'
              % plugin_host.plugin_data_dir(entry, user, 'user'))
        ctx = host._make_ctx(entry)
        check(os.path.normcase(ctx.data_dir) == os.path.normcase(expected),
              'HostContext.data_dir 走同一路径：%s' % ctx.data_dir)
        check(os.path.isdir(expected), '用户模式数据目录已创建')
        check(not os.path.isdir(os.path.join(entry.dir, 'data')),
              '用户模式没有在安装目录写插件 data')

    runtime_mode.set_mode('admin')
    check(entry is not None and os.path.normcase(
              plugin_host.plugin_data_dir(entry, inst, 'admin'))
          == os.path.normcase(os.path.join(entry.dir, 'data')),
          '管理员模式保持 <插件目录>\\data（旧路径）')
    host_a = plugin_host.PluginHost(inst, mode='admin', plugins_dir=plugins)
    host_a.load_all(None, write_state=False)
    entry_a = host_a.entry_by_id('safe')
    if entry_a is not None:
        ctx_a = host_a._make_ctx(entry_a)
        check(os.path.normcase(ctx_a.data_dir)
              == os.path.normcase(os.path.join(entry_a.dir, 'data')),
              '管理员 HostContext 仍指向插件目录\\data：%s' % ctx_a.data_dir)


def test_empty_user_config():
    print('[9] H1 空用户目录首次保存：load_cfg 只吞缺失文件，坏配置仍报错')
    inst = tempfile.mkdtemp(prefix='wbox_empty_inst_')
    user = tempfile.mkdtemp(prefix='wbox_empty_user_')
    code = (
        'import json, os, sys\n'
        'sys.path.insert(0, %r)\n'
        'sys.argv = ["abg_main.py", "--mode=user"]\n'
        'import panel_state\n'
        'out = {"mode": __import__("runtime_mode").get_mode(),\n'
        '       "cfg": panel_state.CFG}\n'
        'out["before"] = os.path.isfile(panel_state.CFG)\n'
        'cfg = panel_state.load_cfg()\n'
        'out["initial"] = dict(cfg)\n'
        'cfg["poll_interval_sec"] = 1.5\n'
        'panel_state.save_cfg(cfg)\n'
        'out["after"] = os.path.isfile(panel_state.CFG)\n'
        'with open(panel_state.CFG, "r", encoding="utf-8") as f:\n'
        '    out["saved"] = json.load(f)\n'
        'with open(panel_state.CFG, "w", encoding="utf-8") as f:\n'
        '    f.write("{")\n'
        'try:\n'
        '    panel_state.load_cfg()\n'
        '    out["bad_raised"] = False\n'
        'except ValueError:\n'
        '    out["bad_raised"] = True\n'
        'print("RESULT=" + json.dumps(out))\n') % (SRC,)
    rc, out = run_py(code, {'ABG_BASE': inst, 'WBOX_USER_DIR': user})
    check(rc == 0 and 'RESULT=' in out,
          '空用户目录子进程运行成功 rc=%d %s' % (rc, out.strip()[:120]))
    line = [ln for ln in out.splitlines() if ln.startswith('RESULT=')]
    if not line:
        return
    res = json.loads(line[0][7:])
    check(res['initial'] == {} and res['before'] is False,
          '首次 load_cfg 返回空配置而不是 FileNotFoundError（initial=%r before=%r）'
          % (res['initial'], res['before']))
    check(res['after'] is True
          and os.path.normcase(res['cfg'])
          == os.path.normcase(os.path.join(user, 'config.json')),
          '首次保存生成用户目录 config.json：%s' % res['cfg'])
    check(res['saved'].get('poll_interval_sec') == 1.5,
          '首次保存内容正确：%r' % (res['saved'],))
    check(res['bad_raised'] is True,
          '坏 JSON 仍抛 ValueError，不被伪装成空配置')


def test_user_txn_skip():
    print('[10] L2 普通模式跳过管理员安装事务恢复，并留下明确日志')
    inst = tempfile.mkdtemp(prefix='wbox_txn_inst_')
    user = tempfile.mkdtemp(prefix='wbox_txn_user_')
    code = (
        'import json, sys, types\n'
        'sys.path.insert(0, %r)\n'
        'sys.argv = ["abg_main.py", "--mode=user"]\n'
        'import runtime_mode, panel_env, guard_core\n'
        'logs = []\n'
        'guard_core.log = logs.append\n'
        'calls = []\n'
        'fake = types.ModuleType("install_txn")\n'
        'fake.recover = lambda *a, **k: (calls.append(a) or '
        '{"action": "probe", "text": "fake"})\n'
        'sys.modules["install_txn"] = fake\n'
        'user_res = guard_core._recover_install_txn()\n'
        'user_calls = len(calls)\n'
        'runtime_mode.set_mode("admin")\n'
        'admin_res = guard_core._recover_install_txn()\n'
        'print("RESULT=" + json.dumps({"user_calls": user_calls,\n'
        '    "admin_calls": len(calls) - user_calls,\n'
        '    "user_res": user_res, "admin_action": (admin_res or {}).get("action"),\n'
        '    "logs": logs}))\n') % (SRC,)
    rc, out = run_py(code, {'ABG_BASE': inst, 'WBOX_USER_DIR': user})
    check(rc == 0 and 'RESULT=' in out,
          '事务分流子进程运行成功 rc=%d %s' % (rc, out.strip()[:120]))
    line = [ln for ln in out.splitlines() if ln.startswith('RESULT=')]
    if not line:
        return
    res = json.loads(line[0][7:])
    check(res['user_calls'] == 0 and res['user_res'] is None,
          '普通模式一次也没调用 install_txn.recover')
    check(any('跳过安装事务恢复' in m for m in res['logs']),
          '普通模式留下明确日志：%r'
          % ([m for m in res['logs'] if '事务' in m][:1],))
    check(res['admin_calls'] == 1 and res['admin_action'] == 'probe',
          '管理员模式照旧收尾安装事务')


def main():
    try:
        test_parse()
        test_objects()
        test_user_dir()
        test_guard_user_run()
        test_privilege_and_overlay()
        test_plugin_skip()
        test_plugin_data_dir()
        test_empty_user_config()
        test_user_txn_skip()
    finally:
        # 本文件之外的模块共享 runtime_mode：跑完必须回 admin，别把后跑的
        # 测试/模块带进普通用户口径。
        runtime_mode.set_mode('admin')
        runtime_mode.reset_for_tests()
    print('')
    if FAILED:
        print('FAILED %d：%s' % (len(FAILED), FAILED))
        sys.exit(1)
    print('ALL PASS')


if __name__ == '__main__':
    main()
