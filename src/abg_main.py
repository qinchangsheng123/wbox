# -*- coding: utf-8 -*-
"""WBOX 统一入口（单 exe）。

双击 / 无参数             -> 设置面板（管理员模式，与旧版一致）
--settings [--mode=...]   -> 设置面板（显式；面板自我提权重开时也会带上）
--settings --mode=user    -> 普通用户模式设置面板（安装器快捷方式用）
--guard [--mode=...]      -> 无窗口常驻守护（缺省管理员模式；计划任务用这个）
--self-test               -> 守护只读自检，结果写 self_test.txt
--self-check              -> 面板/依赖/DPI 自检，结果写 settings_selfcheck.txt
--layout-check            -> 多分辨率布局检查，结果写 layout_check.txt
--diag                    -> 生成诊断包（日志/事件流/崩溃记录/配置/插件状态）并打印路径
/uninstall [/S]           -> 卸载（v2.6.0 起注册表 UninstallString 指向这里，
                             不再放 Uninstall_Wingman.exe 全量副本）

v2.19.0：`--mode=admin|user`（缺省 admin）必须在 import panel_env / guard_core /
settings_gui **之前**解析——这些模块在 import 时就把数据目录、管道名、mutex
固化成常量。非法取值直接报错退出，绝不静默回退成管理员模式。

设置面板、常驻守护、三类自检共用一份 Python 运行时，避免重复打包
5MB 的 bootloader 与标准库。
"""
import os
import sys

# 只 import 无 Win32 / tkinter 依赖的小模块：解析完模式再进业务模块。
import runtime_mode


def _fatal(text):
    """无控制台的 noconsole 包里也要让用户看到启动错误。"""
    try:
        import ctypes
        ctypes.windll.user32.MessageBoxW(0, text, 'WBOX', 0x10)
    except Exception:
        pass
    try:
        print(text)
    except Exception:
        pass


def main():
    args = sys.argv[1:]
    err = runtime_mode.set_from_argv(args)
    if err:
        _fatal(err)
        return 2
    if runtime_mode.is_user() and '--elevated' in args:
        _fatal('普通用户模式不支持 --elevated（该开关只用于管理员模式防提权循环）')
        return 2

    # 到这里才 import 带路径常量的模块。
    import panel_env
    base = panel_env.DATA_DIR
    data_err = panel_env.ensure_data_dir()
    if data_err:
        _fatal(data_err)
        return 1

    low_args = [a.lower() for a in args]
    if '/uninstall' in low_args or '--uninstall' in low_args:
        # 卸载要删计划任务 / 机器级安装目录：普通模式一律拒绝，不交给下游
        # 去"失败一半"。管理员意图但当前未提权时**必须继续调用
        # uninstall_core.main()**：它内部的 ensure_admin() 会用 runas 重开
        # 自己（v2.19.0 一度在这里提前拦截，导致非提权卸载直接失败）。
        # /S 是静默卸载：拒绝时也不能弹模态框，否则无人值守卸载会卡死。
        silent = '/s' in low_args
        if runtime_mode.is_user():
            msg = ('普通用户模式不能卸载 WBOX。请打开「设置 → 应用 → 已安装的应用」'
                   '卸载 WBOX，或以管理员身份运行 WBOX.exe /uninstall。')
            if silent:
                try:
                    print(msg)
                except Exception:
                    pass
                return 1
            _fatal(msg)
            return 1
        import uninstall_core
        return uninstall_core.main()

    # v2.13.0：诊断包。日志/事件流/崩溃记录/配置/插件状态打成一个 zip，
    # 方便用户直接把文件发过来，不必手工翻安装目录。
    if '--diag' in args:
        import events
        path = ''
        try:
            path = events.bundle(base)
        except Exception:
            path = ''
        if not path:
            try:                      # 数据目录只读时退到桌面
                desktop = os.path.join(os.environ.get('USERPROFILE', ''),
                                       'Desktop')
                if os.path.isdir(desktop):
                    path = events.bundle(base, os.path.join(
                        desktop, 'wbox-diag.zip'))
            except Exception:
                path = ''
        try:
            with open(os.path.join(base, 'diag_path.txt'), 'w',
                      encoding='utf-8') as f:
                f.write(path or '')
        except Exception:
            pass
        print(path or '诊断包生成失败（数据目录不可写？）')
        return 0 if path else 1

    if '--guard' in args or '--self-test' in args:
        # noconsole 打包后 sys.stdout 可能为 None，自检输出重定向到文件
        if '--self-test' in args:
            try:
                sys.stdout = open(os.path.join(base, 'self_test.txt'), 'w',
                                  encoding='utf-8')
                sys.stderr = sys.stdout
            except Exception:
                pass
        # v2.5.0：守护进程的崩溃落盘（faulthandler + excepthook）必须赶在
        # guard_core 之前装好——晚了就接不住启动期的崩溃。
        try:
            import crash_log
            crash_log.install(base)
            import atexit
            atexit.register(crash_log.clear_if_empty)
        except Exception:
            pass
        import guard_core
        return guard_core.main(runtime_mode.get_mode())

    # 无参数 / --settings / --elevated 一律进设置面板。
    # 面板自己判断 config.json 是否可写：管理员模式不可写且未提权时用
    # ShellExecuteW(runas) 带 "--settings --elevated --mode=admin" 重开自己；
    # --elevated 只用于防止无限提权循环，普通用户模式绝不自动提权。
    import settings_gui
    return settings_gui.main(runtime_mode.get_mode())


if __name__ == '__main__':
    sys.exit(main() or 0)
