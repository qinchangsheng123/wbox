# AGENTS.md

本文件是 wbox-rs 仓库的架构与开发规范，适用于整个仓库。内容对应分层解耦（Phase 2B）后的真实目录与模块；后续 AI/开发者改代码前必须先读本文件。全文使用简体中文，不写与当前代码不符的路径或虚构模块。

## 1. 四层划分、职责与对应目录 / crate

运行时按「核心层 / 插件层 / 面板层 / 平台层」四层组织，另有一组不参与运行时四层调用的独立工具链与共享安全服务。

### 1.1 核心层

职责：规则、状态模型、配置校验与守护调度。只做规则与状态协调，不碰界面，不直接调用 Windows API 细节；系统能力经平台层 trait 注入。

- `crates/wbox-core/src/gates.rs`：会话/清理闸门纯规则（冷却剩余由调用方注入的最近清理时间戳与当前时间计算，不读文件、不调 Win32）。
- `crates/wbox-core/src/config.rs`：`Config` 及子配置模型、加载/热更新、生产键归一化（`production_defaults`、`normalize`）、只读扩展键查询函数（`read_config_extension_str`、`read_config_extension_u64`、`instance_key_from_file`、`log_max_kb_from_file`）。
- `crates/wbox-core/src/config_schema.rs`：配置 schema 校验 `validate`、值范围修正与 `Issue` 输出；只被 `config` 与宿主调用，不反向依赖业务面板。
- `crates/wbox-core/src/procs.rs`：`ProcEntry` / `ProcSnapshot` 数据模型与进程系统入口，经 `ProcSession` / `ProcSnapshotProvider` 注入平台实现。
- `crates/wbox-core/src/game_lib.rs`：游戏库扫描与识别规则，注册表/盘符/文件系统访问全部经 `GameLibraryPlatform` trait 注入。
- `crates/wbox-core/src/events.rs`：`EventLog` JSONL 追加与多代轮转（`guard_rs.log` → `.1`/`.2`/`.3`），日志上限从 `config` 的只读扩展键函数获取。
- 守护组合根与调度：`src/main.rs`（主循环、500ms 配置热加载、会话状态机、命名管道命令分发、插件宿主调度与钩子超时治理、退出清理）。`src/main.rs` 是组合根，不得把核心规则下沉为业务面板私有逻辑。
- 核心层辅助文件：`crates/wbox-core/src/lib.rs`（模块入口与兼容 re-export）、`crates/wbox-core/src/win_util.rs`（`wide`、`now_secs`、`atomic_write_bytes` 等共享路径/时间/原子写工具）、`crates/wbox-core/src/snapshots/`（配置迁移与插件状态 insta 快照基线）。

核心层禁止：直接 `use windows::`、直接调 Win32/WMI/注册表/COM、直接读取插件私有状态文件（如 `data/ace_state.json`、`data/hud.json`、`shutdown_alert.tmp` 等）。

### 1.2 插件层

职责：按 ABI v2 契约加载、校验、分发与隔离插件；插件只依赖契约面与受控平台门面，不直写配置、不直接绑定 Win32 细节。

- `src/plugins_loader.rs`：插件 zip 解包、清单/指纹/验签校验、DLL 加载、重复 id 处理与宿主装载。
- 8 个内置插件 crate（各自 `crates/plugin-*/src` 与 `plugin.json`）：
  - `crates/plugin-ace`（id `ace`）
  - `crates/plugin-afterburner`（id `afterburner`）
  - `crates/plugin-desktop-hud`（id `desktop_hud`）
  - `crates/plugin-gamepp`（id `gamepp`）
  - `crates/plugin-idle-shutdown`（id `idle_shutdown`）
  - `crates/plugin-local-ai`（id `local_ai`）
  - `crates/plugin-popup`（id `popup`）
  - `crates/plugin-shutdown-bin`（id `shutdown_bin`）
- `crates/wbox-core/src/abi.rs`：ABI v2 契约（`ABI_VERSION = 2`、`export_plugin!` 三导出符号 `wbox_abi_version` / `wbox_plugin_new` / `wbox_plugin_drop`）。
- `crates/wbox-core/src/plugin.rs`：`Plugin` trait、`TickEnv`、`SessionEvent`、`PluginHost` 分发治理与 `PluginStat` 状态统计。

插件层允许依赖：ABI v2 契约面 `wbox_core::{abi, plugin, config, events, procs}` 与显式受控平台门面 `wbox_core::platform::*`。插件层禁止：直接 `use windows::` 或 `std::os::windows` 底层封装、直接读写 `config.json`、引用核心内部规则模块（`gates`、`config_schema`、`game_lib`、已删除的 `linkage`/`plugin_versions` 等）、引入未受控的根路径平台别名。

### 1.3 面板层

职责：展示、窗口交互与只读快照展示；所有配置修改与守护管理命令经命名管道或受控平台桥接发出。

- `src/gui_cpui/**`：`mod.rs`、`icons.rs`、`list.rs`、`settings.rs`、`titlebar.rs`、`widgets.rs`（面板 UI 与设置页）。
- `src/registry.rs`、`src/store.rs`：只读状态快照解析与命名管道命令适配（`store.rs` 明确不直接写 `config.json`）。
- `src/skin.rs`、`src/skinpack.rs`：皮肤资源解析与皮肤包处理。

面板层禁止：直接写 `config.json`；直接调用 `guardctl`、`plugins_loader` 或 `windows::`；直接修改核心配置或绕过管道写核心规则状态。守护未运行时的唯一启动入口见 §2 受控边界 1。

### 1.4 平台层

职责：集中封装 Windows API、命名管道、WMI、注册表、计划任务、外部进程与宿主状态适配。

- `crates/wbox-core/src/platform/**`：
  - `mod.rs`：平台 trait 与默认提供者（`ProcSession`、`ProcSnapshotProvider`、`default_process_provider`、`GameLibraryPlatform`、`default_game_library_platform`、`RegHive`、`DirEntryInfo`）。
  - `proc_win.rs`：进程查询/关闭/启动等 Win32 进程封装。
  - `throttle.rs`：进程优先级/亲和性/IO 优先级限速封装。
  - `gpu.rs`：GPU/显存采样（DXGI/PDH 等）。
  - `ace.rs`：ACE 服务状态与操作封装（`AceServicePlatform` 及 Windows 实现；受 `ace-service` feature 控制）。
  - `wmi_events.rs`：WMI 事件查询（受 `wmi` feature 控制）。
  - `sysinfo.rs`：`sysinfo` 进程快照提供者（受 `sysinfo-procs` feature 控制）。
  - `game_sys.rs`：游戏库默认 `GameLibraryPlatform` 实现（winreg/盘符/文件系统，受 `game-lib` feature 控制）。
  - `daemon.rs`：插件侧命名管道配置客户端（`DaemonTransport`、`NamedPipeTransport`、`config_get_with`/`config_patch_with` 与 named 快捷入口）。
  - `win_ui.rs`：窗口、GDI、菜单、DPI、消息循环封装。
  - `win_sys.rs`：特权、关机、回收站、COM 初始化、系统时间/CPU/内存、频率、外部命令与记事本打开等封装。
- 宿主平台文件：
  - `src/platform/mod.rs`：宿主平台门面与唯一离线启动桥接 `start_guard_when_offline()`；以及对话框、管理员检测、图标、资源管理器/URL 打开、日志可写探测、GUI 激活等。
  - `src/platform/state.rs`：宿主状态契约与业务元数据适配（`GUARD_TASK_NAME`、`GUARD_LEGACY_TEST_TASK_NAME`、`pick_guard_task`、`resolve_guard_task`、`PLUGIN_PRIVATE_STATE_FILES`/`plugin_state_files`、`ace_last_clean_ts`、`now_secs_f64`、`read_shutdown_alert`）。
  - `src/platform/task.rs`：计划任务 COM/PowerShell 统一封装（`TaskStatus`、`query_task`、`start_task`、`set_triggers_enabled`、`register_logon_task`、`unregister_task`、`ps_*` 兜底），自包含并同时供宿主与安装器复用。
- `src/pipe.rs`：命名管道协议与客户端/服务端辅助。
- `src/tray.rs`：托盘图标与菜单/消息处理。
- `src/single.rs`：单实例互斥量（支持 `instance_key` 后缀隔离）。
- `src/guardctl.rs`：参数化的守护控制平台接口（任务查询/启停/自启、写 `stop.flag`、诊断 zip 打包）；任务名与回退策略由宿主 `src/platform/state.rs` 传入，本模块不硬编码业务任务名或插件私有文件名。

### 1.5 非运行时四层的独立工具链与共享安全服务

这些文件不参与运行时四层的主链调用，按独立边界维护，但可复用平台层与安全服务：

- `src/installer.rs`：安装/升级/回滚/卸载事务与校验链（目录布局、P1 校验链、`TaskCtl`/`RealTask` 等）；通过 `#[path = "platform/task.rs"] mod task_sched;` 复用任务平台封装，不复制 COM/PowerShell 实现。
- `src/bin/wbox_installer.rs`：安装器 CLI 入口（`init`/`gen-release`/`add-version`/`verify`/`switch`/`rollback`/`status`/`uninstall`/`task-status` 等）。
- `src/bin/wbox_setup.rs`：SFX 自解压外层（解包、转发参数给 `wbox_installer`）。
- `src/plugin_sign.rs`：minisign 验签、公钥指纹与清单校验的共享安全服务；插件加载与安装器校验复用，严禁削弱或绕过。
- `docs/plugin-template/`：第三方插件模板（`Cargo.toml`、`plugin.json`、`README.md`、`src/lib.rs`、`src/hello.rs`），演示 ABI v2 最小插件结构。

## 2. 依赖方向规则（允许与禁止矩阵）

### 2.1 允许方向

| 调用方 | 允许依赖 | 说明 |
| --- | --- | --- |
| 面板层（`src/gui_cpui/**`、`registry.rs`、`store.rs`、`skin*.rs`） | 命名管道协议（`pipe.rs`/`store.rs`）、宿主平台门面（`src/platform/mod.rs`） | 只读快照展示；配置/任务/插件操作经管道命令或平台门面 |
| 核心层（`crates/wbox-core/src/{gates,config,config_schema,procs,game_lib,events}.rs`、`src/main.rs`） | 平台层 trait/适配（`crates/wbox-core/src/platform/**`、`src/platform/**`）、`win_util.rs` | 规则与调度不直接调用 Win32/WMI/注册表 |
| 插件层（`crates/plugin-*`、`plugins_loader.rs`） | ABI v2 契约面（`wbox_core::{abi,plugin,config,events,procs}`）+ `wbox_core::platform::*` | 不访问核心内部规则模块，不直接 `use windows::` |
| `config` | `config_schema`（单向） | `Config::parse_text_checked`/`apply_config_patch` 调 `config_schema::validate`；`config_schema` 不依赖 `config` |
| 独立工具链（`installer.rs`、`src/bin/wbox_*`） | `src/platform/task.rs`、`src/plugin_sign.rs`、`wbox_core::win_util` | 安装/验签复用平台任务封装与安全服务 |

### 2.2 严格禁止

- 下层反向依赖上层：平台层不得依赖面板业务逻辑、具体插件实现或核心规则实现（允许引用核心层共享数据模型，如 `crate::procs::ProcSnapshot`，以及同层的 `guardctl`/`tray`/`single`）；核心规则不得反向依赖面板或具体插件实现；`config_schema` 不得反向依赖 `config`。
- 面板层直接写 `config.json`，或直接调用 `guardctl`、`plugins_loader`、`windows::`/`std::os::windows` 底层封装。
- 核心规则直接调用 Win32/WMI/注册表/COM，或直接读取插件私有状态文件（`data/*` 中的插件落盘文件）。
- 插件直接写 `config.json`、直接 `use windows::` 或 `std::os::windows`、引用 `wbox_core::gates`/`config_schema`/`game_lib`/`linkage`/`plugin_versions` 等核心内部规则模块。
- 形成模块循环依赖（包括 `config` 与 `config_schema`、`src/platform` 与核心规则之间）。

### 2.3 保留的 3 处受控边界

以下边界受物理/ABI 约束保留，后续维护必须严格遵守，不得随意扩散：

1. 守护未运行时的唯一启动桥接：`src/platform/mod.rs::start_guard_when_offline()`。面板只能经此平台门面间接拉起计划任务，禁止面板直接调用 `guardctl`。
2. ABI v2 冻结下插件经 `wbox_core::platform::*` 调用系统能力的受控门面（`daemon`/`win_ui`/`win_sys`/`gpu`/`ace`/`throttle`/`proc_win` 等）。插件仍编译期链接 `wbox_core` 的 ABI 契约与平台门面；彻底零链接的纯回调模式属于未来 ABI v3，不得在 ABI v2 上擅自改动。
3. 宿主诊断/状态适配清单：`src/platform/state.rs`（`PLUGIN_PRIVATE_STATE_FILES` 等）。新增插件私有状态文件必须在此登记后交给诊断打包接口；核心层禁止直接读取插件私有文件。

## 3. 接口约定

### 3.1 面板/插件 <-> 守护：命名管道协议

- 协议位置：`src/pipe.rs`；命令分发在 `src/main.rs::dispatch_daemon_json`。
- 当前命令：`config_get`、`config_patch`、`guard_task_state`、`guard_autostart_set`、`guard_stop`、`diag_export`、`plugin_list`、`plugin_confirm`、`plugin_install`、`plugin_uninstall`；保留兼容 `ping`（回 `pong`）与 `status`（回运行时快照 JSON）。
- 帧格式：单行 JSON 请求，请求以 `\n` 或 NUL 结束（兼容旧客户端收到数据后静默判定结束）；服务端响应以 NUL 结束。单请求上限 `MAX_REQUEST_BYTES = 256 * 1024`（256KiB），客户端单响应读取上限 `MAX_CLIENT_RESPONSE_BYTES = 1024 * 1024`（1MiB）。
- 配置写回：所有修改必须经守护 `config_patch` / `apply_config_patch` 流程，使用 `config_schema::validate` 校验修正后，经 `wbox_core::win_util::atomic_write_bytes` 原子落盘，并把 `Issue` 写入 `config_issues.json`；面板与插件不得自行写 `config.json`。
- 插件侧配置访问：只能通过 `wbox_core::platform::daemon`（`DaemonTransport`/`NamedPipeTransport`、`config_get_with`/`config_patch_with` 或 named 入口）；守护未连接时返回包含「守护未连接」的错误，禁止回退直写文件。

### 3.2 核心 <-> 平台：trait 注入与可脱离 Windows 单测

- `crates/wbox-core/src/platform/mod.rs` 定义 `ProcSession`、`ProcSnapshotProvider`、`GameLibraryPlatform` 等 trait，提供 `default_process_provider()`、`default_game_library_platform()` 默认实现；核心规则（`procs.rs`、`game_lib.rs`、`gates.rs`）通过 trait 或注入参数获取系统状态。
- `crates/wbox-core/src/platform/ace.rs` 定义 `AceServicePlatform` 并保留兼容门面；`platform/daemon.rs` 定义 `DaemonTransport` 供插件配置管道 mock 测试。
- 核心规则新增系统依赖时必须先定义 trait/注入点，并补充内存 mock 单元测试，确保不依赖真实 Windows API 即可 `cargo test`。

### 3.3 插件 ABI v2 冻结红线

- `ABI_VERSION = 2`（`crates/wbox-core/src/abi.rs`）；`export_plugin!` 必须且只能导出 `wbox_abi_version` / `wbox_plugin_new` / `wbox_plugin_drop`。
- `Plugin` trait 方法签名、`TickEnv`、`Config`、`ProcSnapshot`、`ProcEntry` 字段布局全部冻结；`Config` 布局由 `crates/wbox-core/src/config.rs` 的 `config_layout_frozen` 测试保护，禁止轻易修改。
- 配置扩展键（如 `instance_key`、`log_max_kb`）不得加入 `Config` 结构体；只读查询统一走 `wbox_core::config` 的只读扩展键函数（`read_config_extension_str`、`read_config_extension_u64`、`instance_key_from_file`、`log_max_kb_from_file`）。
- 插件加载、清单校验、公钥指纹绑定与 `minisign` 验签流程（`src/plugins_loader.rs`、`src/plugin_sign.rs`、`src/installer.rs`）不可擅改；不得以兼容或调试为名跳过校验。
- `wbox-core` 的 feature flag（`wmi`、`ace-service`、`sysinfo-procs`、`game-lib`、`gpu`）只影响模块编入，不得影响 `Config`/`Plugin`/`TickEnv`/`ProcSnapshot` 布局。

## 4. 给后续 AI 的硬性要求

1. 改代码前先确认改动属于哪一层，对照 §1 核实目标文件与 crate 归属；只改指定层，禁止顺手重构无关层或改变既有功能行为。
2. 严格遵守 §2 依赖矩阵与 3 处受控边界；需要新增跨层调用、新增 crate、新增外部依赖或触及 ABI v2 时，必须先停下来说明原因、影响范围与替代方案，等主人确认后再动手。
3. 不引入新框架、不新增大依赖；保持 `--offline` 可构建、可测试；不修改 `Cargo.lock` 中无依据的版本。
4. 改动完成后必须运行 `cargo test --workspace --offline`（以及相关 `cargo check -p <crate> --offline`）并保证全绿；未通过不得提交。
5. 如实汇报：改了哪一层/哪些文件、测试输出摘要、grep/验证证据、遗留风险与受控边界影响；未经确认严禁 `git push`。
6. 禁止读取或泄露密钥/token/订阅地址/`secrets.local.md`；禁止触碰 `C:\Users\Administrator\orca\projects`、`F:\jk`、`F:\WBOX-RS\config.json` 等禁区路径及原始工作区；不创建无关文件或提交忽略的 vendor 文件。
