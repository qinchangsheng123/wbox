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
- `crates/wbox-core/src/host_api.rs`：ABI v3 纯契约面 `HostApi` / `HostHandle` 与平台无关值类型/窗口常量（零 `windows` 依赖、零 `unsafe`）；所有插件系统能力必须经该回调执行。
- 守护组合根与调度（P5 已从 `src/main.rs` 拆为职责模块，均在 `src/*.rs`，不新增 crate）：
  - `src/main.rs`：入口与子命令分发。
  - `src/daemon.rs`：守护主循环、500ms 配置热加载、会话状态机、插件看门狗告警落日志与退出清理。
  - `src/commands.rs`：命名管道命令分发 `dispatch_daemon_json`、`plugin_list` 元数据/缓存构造。
  - `src/selfcheck.rs` / `src/cli.rs` / `src/crash_hook.rs`：自检与探测超时、CLI 子命令、C19 崩溃日志钩子。
  `src/main.rs`/`src/daemon.rs` 是组合根，不得把核心规则下沉为业务面板私有逻辑。
- 核心层辅助文件：`crates/wbox-core/src/lib.rs`（模块入口与兼容 re-export）、`crates/wbox-core/src/win_util.rs`（`wide`、`now_secs`、`atomic_write_bytes` 等共享路径/时间/原子写工具）、`crates/wbox-core/src/snapshots/`（配置迁移与插件状态 insta 快照基线）。

核心层禁止：直接 `use windows::`、直接调 Win32/WMI/注册表/COM、直接读取插件私有状态文件（如 `data/ace_state.json`、`data/hud.json`、`shutdown_alert.tmp` 等）。

### 1.2 插件层

职责：按 ABI v3 契约加载、校验、分发与隔离插件；插件只依赖契约面并通过 `HostApi` 回调调用宿主能力，不直写配置、不直接绑定 Win32 细节、不链接平台实现。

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
- `crates/wbox-plugin-linkage`：插件层内部共享联动引擎（供 `plugin-afterburner` 与 `plugin-gamepp` 复用会话/重开/家族清理状态机；不含 `plugin.json`，打包脚本自动跳过；同样遵循 `default-features = false`、零 `windows`、零 `unsafe` 约束）。
- `crates/wbox-core/src/abi.rs`：ABI v3 契约（`ABI_VERSION = 3`、`export_plugin!` 三导出符号 `wbox_abi_version` / `wbox_plugin_new` / `wbox_plugin_drop`；旧 ABI v2 由加载器明确拒绝）。
- `crates/wbox-core/src/plugin.rs`：`Plugin` trait（含 `bind_host(HostHandle)`）、`TickEnv`、`SessionEvent`、`PluginHost` 分发治理与 `PluginStat` 状态统计。每个插件实例托管到专用工作线程，通过 mpsc + `recv_timeout` 施加看门狗超时（见 §3.4）。

插件层允许依赖：ABI v3 契约面 `wbox_core::{abi, plugin, config, events, procs, host_api, win_util}`（`win_util` 仅限纯 `std` 时间/锁工具；插件写盘仍必须经 `HostApi::atomic_write_bytes`，不得直写文件）；`Cargo.toml` 固定 `wbox-core = { path = "../wbox-core", default-features = false }`。插件层禁止：`wbox_core::platform::*`、直接 `use windows::` 或 `std::os::windows`、源码中的 `unsafe {}` 块、直接读写 `config.json`、引用核心内部规则模块（`gates`、`config_schema`、`game_lib`、`linkage`/`plugin_versions` 等）、引入未受控的根路径平台别名。宿主加载器在 `on_config`/`on_tick` 前注入 `Arc::new(RealHostApi)`。

### 1.3 面板层

职责：展示、窗口交互与只读快照展示；所有配置修改与守护管理命令经命名管道或受控平台桥接发出。

- `src/gui_cpui/**`：`mod.rs`、`icons.rs`、`list.rs`、`settings.rs`、`titlebar.rs`、`widgets.rs`（面板 UI 与设置页）。
- `src/registry.rs`、`src/store.rs`：只读状态快照解析与命名管道命令适配（`store.rs` 优先管道；仅守护明确未运行时经核心 `config::apply_config_patch` 受控离线写，见 §2.3 第 4 条；`registry.rs::load_for_panel` 在守护离线时只读回退复用命令模块 `crate::commands::build_plugin_metadata`，见 §2.3 第 5 条）。写/控制命令的访问控制由命名管道 DACL 与 `store.rs` 在线路径承担（见 §2.3 第 6 条）。
- `src/skin.rs`、`src/skinpack.rs`：皮肤资源解析与皮肤包处理。

面板层禁止：直接写 `config.json`、直接引用 `config_schema`/`windows::`；直接调用 `guardctl`、`plugins_loader`；直接修改核心配置或绕过管道写核心规则状态。离线配置写回只能由 `src/store.rs` 调核心 `wbox_core::config::apply_config_patch`，`src/gui_cpui/**` 仍只调 `store::config_patch`；离线插件清单只读展示只允许走 §2.3 第 5 条的 `registry::load_for_panel`。守护未运行时的唯一启动入口见 §2 受控边界 1。

### 1.4 平台层

职责：集中封装 Windows API、命名管道、WMI、注册表、计划任务、外部进程与宿主状态适配。

- `crates/wbox-core/src/platform/**`：
  - `mod.rs` / `host_api.rs`：平台 trait、默认提供者与 `RealHostApi`（唯一真实 `HostApi` 实现，集中转发到 `daemon`/`gpu`/`proc_win`/`throttle`/`ace`/`win_sys`/`win_ui`）。整个 `platform/**` 仅在 `platform` feature 下编译；`windows` 依赖为可选并由 `platform` 开启。
  - `proc_win.rs`：进程查询/关闭/启动等 Win32 进程封装。
  - `throttle.rs`：进程优先级/亲和性/IO 优先级限速封装。
  - `gpu.rs`：GPU/显存采样（DXGI/PDH 等）。
  - `ace.rs`：ACE 服务状态与操作封装（`AceServicePlatform` 及 Windows 实现；受 `ace-service` feature 控制）。
  - `wmi_events.rs`：WMI 事件查询（受 `wmi` feature 控制）。
  - `sysinfo.rs`：`sysinfo` 进程快照提供者（受 `sysinfo-procs` feature 控制）。
  - `game_sys.rs`：游戏库默认 `GameLibraryPlatform` 实现（winreg/盘符/文件系统，受 `game-lib` feature 控制）。
  - `daemon.rs`：命名管道配置客户端（`DaemonTransport`、`NamedPipeTransport`），由宿主 `RealHostApi` 回调转发给插件；`NamedPipeTransport` 直接按 JSON 单行协议发送请求（不再携带应用层 `auth` 令牌字段），命令级错误码 `code` 由 `host_api::check_daemon_ok` 统一保留。
  - `win_ui.rs`：窗口、GDI、菜单、DPI、消息循环封装。
  - `win_sys.rs`：特权、关机、回收站、COM 初始化、系统时间/CPU/内存、频率、外部命令、记事本打开以及统一用户 SID 封装（`token_user_sid_string` / `current_user_sid_string_checked` / `current_user_sid_string`，按 `usize` 对齐缓冲并经 `ConvertSidToStringSidW` 解析，供 `src/pipe.rs` 与 `src/installer.rs` 复用）。
- 宿主平台文件：
  - `src/platform/mod.rs`：宿主平台门面与唯一离线启动桥接 `start_guard_when_offline()`；以及对话框、管理员检测、图标、资源管理器/URL 打开、日志可写探测、GUI 激活等。
  - `src/platform/state.rs`：宿主状态契约与业务元数据适配（`GUARD_TASK_NAME`、`GUARD_LEGACY_TEST_TASK_NAME`、`pick_guard_task`、`resolve_guard_task`、`PLUGIN_PRIVATE_STATE_FILES`/`plugin_state_files`、`ace_last_clean_ts`、`now_secs_f64`、`read_shutdown_alert`）。
  - `src/platform/task.rs`：计划任务 COM/PowerShell 统一封装（`TaskStatus`、`query_task`、`start_task`、`set_triggers_enabled`、`register_logon_task`、`unregister_task`、`ps_*` 兜底），自包含并同时供宿主与安装器复用。
- `src/pipe.rs`：命名管道协议与客户端/服务端辅助。服务端采用重叠 I/O + 事件等待的固定工作线程池（无 Peek/休眠轮询，慢客户端不阻塞其它连接，`on_beat` 异步日志线程），保持裸文本 `ping`/`status` 与 JSON 命令 100% 兼容；首实例必须带 `FILE_FLAG_FIRST_PIPE_INSTANCE` 同步创建，被抢占或创建失败时 fail-closed 写严重日志并拒绝启动，绝不静默降级并存；`PIPE_SDDL` 与当前用户（SYSTEM 下为活动控制台用户）精确 SID 最小读写 ACE 构成访问控制边界，`reply_error_message` 负责命令级错误码透传。
- `src/tray.rs`：托盘图标与菜单/消息处理。
- `src/single.rs`：单实例互斥量（支持 `instance_key` 后缀隔离）。
- `src/guardctl.rs`：参数化的守护控制平台接口（任务查询/启停/自启、写 `stop.flag`、诊断 zip 打包）；任务名与回退策略由宿主 `src/platform/state.rs` 传入，本模块不硬编码业务任务名或插件私有文件名。

### 1.5 非运行时四层的独立工具链与共享安全服务

这些文件不参与运行时四层的主链调用，按独立边界维护，但可复用平台层与安全服务：

- `src/installer.rs`：安装/升级/回滚/卸载事务与校验链（目录布局、P1 校验链、`TaskCtl`/`RealTask`、`apply_install_acl` 安装目录 ACL 收紧等）；通过 `#[path = "platform/task.rs"] mod task_sched;` 复用任务平台封装，不复制 COM/PowerShell 实现。
- `src/bin/wbox_installer.rs`：安装器 CLI 入口（`init`/`gen-release`/`add-version`/`verify`/`switch`/`rollback`/`status`/`uninstall`/`task-status` 等）；默认安装根为 `%ProgramFiles%\WBOX`（`/DIR=` 可显式覆盖）。
- `src/bin/wbox_setup.rs`：SFX 自解压外层（解包、转发参数给 `wbox_installer`）。
- `src/plugin_sign.rs`：minisign 验签、公钥指纹与清单校验的共享安全服务；插件加载与安装器校验复用，严禁削弱或绕过。
- `docs/plugin-template/`：第三方插件模板（`Cargo.toml`、`plugin.json`、`README.md`、`src/lib.rs`、`src/hello.rs`），演示 ABI v3 最小插件结构（`default-features = false` + `bind_host`）。

## 2. 依赖方向规则（允许与禁止矩阵）

### 2.1 允许方向

| 调用方 | 允许依赖 | 说明 |
| --- | --- | --- |
| 面板层（`src/gui_cpui/**`、`registry.rs`、`store.rs`、`skin*.rs`） | 命名管道协议（`pipe.rs`/`store.rs`）、宿主平台门面（`src/platform/mod.rs`） | 只读快照展示；配置/任务/插件操作经管道命令或平台门面 |
| 核心层（`crates/wbox-core/src/{gates,config,config_schema,procs,game_lib,events}.rs`、`src/main.rs`） | 平台层 trait/适配（`crates/wbox-core/src/platform/**`、`src/platform/**`）、`win_util.rs` | 规则与调度不直接调用 Win32/WMI/注册表 |
| 插件层（`crates/plugin-*`、`crates/wbox-plugin-linkage`、`plugins_loader.rs`） | ABI v3 契约面（`wbox_core::{abi,plugin,config,events,procs,host_api,win_util}`）；宿主 `plugins_loader.rs` 额外可引用 `wbox_core::platform::RealHostApi` | 编译器强制插件零链接 `wbox_core::platform::*` 与 `windows`；`win_util` 仅复用纯 `std` 时间/锁工具，写盘走 `HostApi` |
| `config` | `config_schema`（单向） | `Config::parse_text_checked`/`apply_config_patch` 调 `config_schema::validate`；`config_schema` 不依赖 `config` |
| 独立工具链（`installer.rs`、`src/bin/wbox_*`） | `src/platform/task.rs`、`src/plugin_sign.rs`、`wbox_core::win_util`、`wbox_core::platform::win_sys::current_user_sid_string_checked` | 安装/验签复用平台任务、SID 封装与安全服务 |

### 2.2 严格禁止

- 下层反向依赖上层：平台层不得依赖面板业务逻辑、具体插件实现或核心规则实现（允许引用核心层共享数据模型，如 `crate::procs::ProcSnapshot`，以及同层的 `guardctl`/`tray`/`single`）；核心规则不得反向依赖面板或具体插件实现；`config_schema` 不得反向依赖 `config`。
- 面板层直接写 `config.json`，或直接调用 `guardctl`、`plugins_loader`、`windows::`/`std::os::windows` 底层封装。
- 核心规则直接调用 Win32/WMI/注册表/COM，或直接读取插件私有状态文件（`data/*` 中的插件落盘文件）。
- 插件直接写 `config.json`、链接/引用 `wbox_core::platform::*`、直接 `use windows::` 或 `std::os::windows`、源码出现 `unsafe {}` 块、引用 `wbox_core::gates`/`config_schema`/`game_lib`/`linkage`/`plugin_versions` 等核心内部规则模块；插件 Cargo 不得开启任何 `wbox-core` feature。
- 形成模块循环依赖（包括 `config` 与 `config_schema`、`src/platform` 与核心规则之间）。

### 2.3 保留的 7 处受控边界

以下边界受物理/ABI 约束保留，后续维护必须严格遵守，不得随意扩散：

1. 守护未运行时的唯一启动桥接：`src/platform/mod.rs::start_guard_when_offline()`。面板只能经此平台门面间接拉起计划任务，禁止面板直接调用 `guardctl`。
2. ABI v3 `HostApi` 宿主能力回调模型：插件只持有 `HostHandle = Arc<dyn HostApi>`，所有进程/限速/ACE/GPU/管道配置/Win32 UI/系统调用经回调由宿主 `platform::RealHostApi` 执行。插件编译期零链接 `wbox_core::platform::*` 与 `windows`（`wbox-core --no-default-features` 可独立编译即为编译器铁证）；不得恢复平台门面直链或绕过 `HostApi` 新增系统调用。
3. 宿主诊断/状态适配清单：`src/platform/state.rs`（`PLUGIN_PRIVATE_STATE_FILES` 等）。新增插件私有状态文件必须在此登记后交给诊断打包接口；核心层禁止直接读取插件私有文件。
4. 守护离线受控配置写通道：`src/store.rs::config_patch` 优先经命名管道发守护 `config_patch`；仅当管道明确返回“管道打开失败（守护未运行/管道未连接）”时，才回退调用核心 `wbox_core::config::apply_config_patch` 校验修正并原子落盘，同时按固定提示告知面板。在线超时/非法响应/命令级失败/配置损坏/IO 失败一律 fail-closed 报错且不覆盖；`src/gui_cpui/**` 仍只调用 `store::config_patch`，不得直接碰文件 IO 或 `config_schema`。
5. 守护离线只读插件清单回退：`src/registry.rs::load_for_panel` 优先经命名管道向守护查询 `plugin_list`；仅当管道明确返回“管道打开失败（守护未运行/管道未连接）”时，才只读调用 `crate::commands::build_plugin_metadata(app_dir, cfg_path)`（与守护 `plugin_list` 同一实现，单源构造 manifest 清单、生产默认值与启用状态）；权限拒绝、管道忙、超时、非法响应、`ok:false` 等非离线错误一律 fail-closed 报错不回退。该回退只读不写任何文件，不替代安装/卸载/确认等在线命令；`src/gui_cpui/**` 只调用 `registry::load_for_panel`，不得自行扫 zip 或拼装元数据。
6. 命名管道访问控制边界（P3）：`src/pipe.rs` 以 `PIPE_SDDL`（`D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)`）+ 当前用户（SYSTEM 运行时为活动控制台会话用户，取不到时仅保留 SYSTEM/Administrators 并告警，绝不放行 Interactive Users）精确 SID 的最小读写 ACE `GRGW` 授权本地受信主体，并配合 `PIPE_REJECT_REMOTE_CLIENTS` 拒绝远程客户端；管道访问控制与命令分发统一由内核 DACL 承担，不再生成/读取运行期会话令牌文件，请求体不再携带 `auth` 字段。只读探活与写/控制高危命令均只受管道 DACL 约束；权限拒绝/管道忙/在线超时等非离线错误一律 fail-closed，不得触发 `store.rs` 离线写回退；命令级失败仍可带 `code` 并由 `reply_error_message`/`check_daemon_ok` 保留错误码前缀。
7. 安装目录 NTFS ACL 边界（公开分发安全对齐）：默认安装根为 `%ProgramFiles%\WBOX`（保留 `/DIR=` 显式覆盖）；安装/初始化目录后调用 `installer::apply_install_acl` 对 `<install_root>\bin`（含 `wbox-rs.exe`、`plugins/` 与版本目录）应用受保护 DACL：仅 `SYSTEM` 与 `Administrators` 完全控制/写入，`Users`/`Authenticated Users` 只读执行（不授予 Owner/Everyone 写权限，不继承自定义盘宽松父目录 ACL，递归跳过 junction/符号链接）；`<install_root>\data` 与 `config.json` 保留 SYSTEM/Administrators/当前用户读写。ACL 应用失败 fail-closed 返回错误，绝不静默放过。

## 3. 接口约定

### 3.1 面板/插件 <-> 守护：命名管道协议

- 协议位置：`src/pipe.rs`；命令分发在 `src/commands.rs::dispatch_daemon_json`（`plugin_list` 缓存也在该模块）。
- 当前命令：`config_get`、`config_patch`、`guard_task_state`、`guard_autostart_set`、`guard_stop`、`diag_export`、`plugin_list`、`plugin_confirm`、`plugin_install`、`plugin_uninstall`；保留兼容 `ping`（回 `pong`）与 `status`（回运行时快照 JSON）。`plugin_list` 在线经守护返回；守护离线时面板经 `registry::load_for_panel` 走 §2.3 第 5 条只读回退。
- 帧格式：单行 JSON 请求，请求以 `\n` 或 NUL 结束（兼容旧客户端收到数据后静默判定结束）；服务端响应以 NUL 结束。单请求上限 `MAX_REQUEST_BYTES = 256 * 1024`（256KiB），客户端单响应读取上限 `MAX_CLIENT_RESPONSE_BYTES = 1024 * 1024`（1MiB）。
- 配置写回：在线修改经守护 `config_patch`，离线回退经 `wbox_core::config::apply_config_patch`（同一 `config_schema::validate` 校验修正 → `win_util::atomic_write_bytes` 原子落盘 → `config_issues.json`）；`gui_cpui` 与插件均不得自行写 `config.json`。
- 插件侧配置访问：只能通过 `HostApi::daemon_config_get` / `daemon_config_patch`（内部经宿主 `platform::daemon` 命名管道）；守护未连接时返回包含「守护未连接」的错误，禁止回退直写文件。
- 访问控制：连接级主体边界由 `PIPE_SDDL` + `PIPE_REJECT_REMOTE_CLIENTS` 承担（见 §2.3 第 6 条），命令请求体不再要求 `auth` 令牌字段；命令级失败响应可带 `{"ok":false,"code":"<错误码>","error":"中文说明"}`，`crate::pipe::reply_error_message` 与 `host_api::check_daemon_ok` 保留错误码前缀；`store::pipe_not_connected` 只识别 `PIPE_OPEN_FAILED`，非离线错误不得回退离线写。
- `plugin_list` 缓存：按 `config.json` 大小/mtime + 插件目录 zip 指纹（文件名/大小/mtime 排序）+ `plugins_reload.flag` 存在性缓存响应；配置补丁、插件安装/卸载、热重载标记变化自动失效重建。

### 3.2 核心 <-> 平台：trait 注入与可脱离 Windows 单测

- `crates/wbox-core/src/procs.rs` 定义始终编译的 `ProcSession` / `ProcSnapshotProvider` 契约与无 `platform` 时的空快照提供者；`crates/wbox-core/src/platform/mod.rs` 提供 `platform` feature 下的真实提供者并 re-export 这两个 trait；`GameLibraryPlatform` 等平台 trait 仍只在 `platform` feature 下存在。核心规则（`procs.rs`、`game_lib.rs`、`gates.rs`）通过 trait 或注入参数获取系统状态。
- `crates/wbox-core/src/platform/ace.rs` 定义 `AceServicePlatform` 并保留兼容门面；`platform/daemon.rs` 定义 `DaemonTransport`；插件单测通过注入 Mock `HostApi`（覆盖所需回调）脱离真实 Windows API 运行。
- 核心规则新增系统依赖时必须先定义 trait/注入点，并补充内存 mock 单元测试，确保不依赖真实 Windows API 即可 `cargo test`。

### 3.3 插件 ABI v3 契约与零链接红线

- `ABI_VERSION = 3`（`crates/wbox-core/src/abi.rs`）；`export_plugin!` 必须且只能导出 `wbox_abi_version` / `wbox_plugin_new` / `wbox_plugin_drop`；加载器严格校验 `wbox_abi_version() == 3` 并明确拒绝 ABI v2 插件。
- `Plugin` trait 方法签名（含 `bind_host(HostHandle)`）、`TickEnv`、`Config`、`ProcSnapshot`、`ProcEntry` 字段布局全部冻结；`Config` 布局由 `crates/wbox-core/src/config.rs` 的 `config_layout_frozen` 测试保护，禁止轻易修改。
- 配置扩展键（如 `instance_key`、`log_max_kb`）不得加入 `Config` 结构体；只读查询统一走 `wbox_core::config` 的只读扩展键函数（`read_config_extension_str`、`read_config_extension_u64`、`instance_key_from_file`、`log_max_kb_from_file`）。
- 插件加载、清单校验、公钥指纹绑定与 `minisign` 验签流程（`src/plugins_loader.rs`、`src/plugin_sign.rs`、`src/installer.rs`）不可擅改；不得以兼容或调试为名跳过校验。
- `wbox-core` 的 feature flag（`platform`、`wmi`、`ace-service`、`sysinfo-procs`、`game-lib`、`gpu`）只影响模块编入，不得影响 `Config`/`Plugin`/`TickEnv`/`ProcSnapshot` 布局；`platform` 开启可选 `windows` 依赖并编译 `platform/**`，插件必须以 `default-features = false` 编译。

### 3.4 插件看门狗机制（P4）

- `PluginHost::push` 为每个插件启动专用工作线程（`wbox-plugin-<id>`），插件实例独占在线程内；`dispatch_config`/`dispatch_session`/`dispatch_on_start`/`dispatch_tick`/`dispatch_on_exit` 经 mpsc 发送 owned 环境（`WorkerEnv`：快照深拷贝一次共享 Arc、EventLog clone、app_dir PathBuf、会话位、now）并由主线程 `recv_timeout` 等待结果。
- 默认看门狗：单钩子 `HOOK_WATCHDOG_TIMEOUT = 2s`，退出阶段所有插件共享 `ON_EXIT_TOTAL_BUDGET = 4s`；测试可用 `PluginHost::with_timeouts` 注入小阈值。超时后主线程立即返回、标记该插件 `degraded`、`last_error` 记录超时并置 `timed_out` 跳过后续全部调度；其它健康插件继续正常执行。
- 治理事件（超时/degraded/降频/工作线程异常）进入 `notices`，由 `daemon.rs::log_host_notices` 以「告警：」写入 `guard_rs.log` 并在 `plugins_state.json`/`status` 中体现 degraded/errors。
- 红线：禁止 `TerminateThread`、禁止 `FreeLibrary`/卸载插件 DLL；超时工作线程保持存活、通道关闭前不释放插件实例，插件 DLL 由宿主进程生命周期保活，避免 `0xC0000005`。`Plugin` trait 签名、`HostApi`、`Config`/`TickEnv` 布局保持不变。

## 4. 给后续 AI 的硬性要求

1. 改代码前先确认改动属于哪一层，对照 §1 核实目标文件与 crate 归属；只改指定层，禁止顺手重构无关层或改变既有功能行为。
2. 严格遵守 §2 依赖矩阵与 6 处受控边界；需要新增跨层调用、新增 crate、新增外部依赖或触及 ABI v3 契约/HostApi 时，必须先停下来说明原因、影响范围与替代方案，等主人确认后再动手。
3. 不引入新框架、不新增大依赖；保持 `--offline` 可构建、可测试；不修改 `Cargo.lock` 中无依据的版本。
4. 改动完成后必须运行 `cargo test --workspace --offline`（以及相关 `cargo check -p <crate> --offline`）并保证全绿；未通过不得提交。
5. 如实汇报：改了哪一层/哪些文件、测试输出摘要、grep/验证证据、遗留风险与受控边界影响；未经确认严禁 `git push`。
6. 禁止读取或泄露密钥/token/订阅地址/`secrets.local.md`；禁止触碰 `C:\Users\Administrator\orca\projects`、`F:\jk`、`F:\WBOX-RS\config.json` 等禁区路径及原始工作区；不创建无关文件或提交忽略的 vendor 文件。
7. `vendor/** -text` 与 `.cargo-checksum.json` 维护铁律：禁止对 vendor 文本做 CRLF 转换；重新 `cargo vendor` 或修改 vendor 内任意文件（含 `.gitignore`）后，必须同步更新对应 `.cargo-checksum.json` 哈希并保证全部条目在 git 中可跟踪（含嵌套 `Cargo.lock` 与被 `.gitignore` 规则误伤的测试夹具），提交前用全新临时 worktree 跑 `cargo test --workspace --offline` 验证全新检出可离线构建。
