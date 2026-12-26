# wbox-rs

WBOX（僚机）的纯 Rust 重写版：Windows x64、纯 Rust DLL 插件、minisign 签名；不提供普通用户模式。

- 当前版本：**v1.0.0-rc.17**（插件 **ABI v3**）
- 官方插件库（独立仓库）：[qinchangsheng123/wbox-plugins](https://github.com/qinchangsheng123/wbox-plugins)
- 插件功能说明（纯文本）：[docs/插件功能说明.txt](docs/插件功能说明.txt)

> 本仓库是公开源码快照，已清理本机路径；内部开发、审查和部署记录不包含在此仓库中。
> `config.json` 和部分工具脚本里的路径为示例值，使用前请改成你自己的环境路径。

## 主要特性（v1.0.0-rc.17）

- **四层解耦架构**：运行时按核心层（`crates/wbox-core` 规则、配置与宿主治理）、插件层（ABI v3 纯回调）、面板层（`src/gui_cpui` CPUI 面板与 `registry.rs`/`store.rs`）、平台层（`crates/wbox-core/src/platform` 与 `src/platform` 的 Win32/WMI/管道/任务封装）组织，依赖只能上层指向下层；完整层职责、依赖矩阵与受控边界见 [AGENTS.md](AGENTS.md)。
- **插件 ABI v3**：宿主与插件之间使用 `HostApi` 回调契约（`HostHandle = Arc<dyn HostApi>`）。8 个官方插件只依赖 `wbox_core` 的契约面（`default-features = false`），编译期零链接 `wbox_core::platform::*` 与 `windows` crate；旧 ABI v2 插件会被加载器明确拒绝。
- **无感托盘残影清理**：守护在游戏会话结束回到空闲后，对经典任务栏 `ToolbarWindow32` 读取 `TBBUTTON`/`TRAYDATA`，仅对已失效句柄调用 `Shell_NotifyIconW(NIM_DELETE)` 清除小飞机/GamePP 等关闭后遗留的通知区死图标，全程不移动鼠标；找不到经典通知栏或删除失败时自动回退到带空闲与代际保护的光标扫描。
- **守护离线受控边界**：守护未运行时，面板配置补丁经核心 `wbox_core::config::apply_config_patch` 校验修正并原子落盘；面板插件清单经 `registry::load_for_panel` 只读回退复用与守护相同的 `build_plugin_metadata`，继续展示本地已安装插件与启用状态；权限拒绝、管道忙、超时、非法响应或命令级失败一律严格报错且不回退。
- **其余能力**：会话/ACE 闸门与限速、策略化优雅关闭联动、弹窗提前拦截、桌面监控悬浮窗、按需本地 AI、夜间任务后自动关机、关机前并行清空回收站、CPUI 设置面板与皮肤、事务化安装器与诊断打包。

## 主要组件

- 守护进程：游戏会话联动、ACE 防护、插件宿主与热重载、托盘、诊断。
- 设置面板：CPUI 风格设置窗口、插件安装/开关、配色与皮肤。
- 安装器：版本目录、校验链、计划任务与快捷方式；`wbox_setup` 自解压安装入口。
- 8 个官方插件（源码在本仓库 `crates/plugin-*`，已签名 zip 包和下载见独立插件库）：
  - `ace` 1.1.3、`afterburner` 1.1.3、`desktop_hud` 1.2.11、`gamepp` 1.1.3
  - `idle_shutdown` 1.4.1、`local_ai` 1.0.3、`popup` 1.1.3、`shutdown_bin` 1.1.5

## 命令行入口

```powershell
wbox-rs.exe selfcheck          # 配置/闸门/ACE/插件/WMI/管道/限速自检；[diag] crash_files=N，最后一行 exit=0
wbox-rs.exe run                # 守护（托盘 + 主循环）
wbox-rs.exe gui                # 设置面板（单实例；第二实例激活已有窗口）
wbox-rs.exe diag               # 生成诊断 zip，stdout 输出路径
wbox-rs.exe plugin-install <zip>
wbox-rs.exe events             # WMI ProcessStartTrace 6 秒冒烟
```

## 构建与测试

工具链：Rust 1.100.0 `x86_64-pc-windows-gnu` + MinGW-w64（binutils/gcc）。
离线依赖固化在 `vendor/`，`.cargo/config.toml` 指向 vendored sources。

```powershell
$env:PATH = 'C:\msys64\mingw64\bin;C:\Users\YourName\.cargo\bin;' + (Join-Path $PWD 'tools\mingw-bin') + ';' + $env:PATH
$env:RUSTFLAGS = '-C linker=C:/msys64/mingw64/bin/x86_64-w64-mingw32-gcc.exe'
$env:CARGO_TARGET_DIR = (Join-Path $PWD 'target\build')

cargo test --workspace --offline
cargo build --release --offline
```

模板与插件必须使用同一把 `wbox_core` 和同一 Rust 工具链/目标编译。

## 目录

| 路径 | 内容 |
|---|---|
| `src/` | 宿主：`main.rs`、`tray.rs`、`registry.rs`、`store.rs`、单实例/管道、安装器与 `guardctl` |
| `src/gui_cpui/` | CPUI 设置面板（`widgets/titlebar/list/settings/icons.rs` 拆分） |
| `src/bin/` | `wbox_installer`、`wbox_setup` 等独立入口 |
| `crates/wbox-core/` | 核心规则、配置、日志、进程与闸门；`src/host_api.rs` 为 ABI v3 纯契约面，`src/platform/` 为 Windows 平台实现 |
| `crates/plugin-*/` | 8 个官方插件的 Rust DLL 源码（ABI v3 纯回调，零平台链接） |
| `docs/` | [插件规范](docs/PLUGIN-SPEC.md)、[插件开发指南](docs/插件开发指南.html)、可复制模板、[插件功能说明](docs/插件功能说明.txt) |
| `tools/` | 发布打包、插件签名、校验与测试辅助脚本（路径为示例，按本机环境调整） |
| `assets/`、`skins/`、`resources/` | 图标、皮肤与构建资源 |
| `vendor/` | 离线构建用 crate 依赖 |

## 插件开发

自 `v1.0.0-rc.15` 起二进制 ABI 为 **3**。插件只依赖 `wbox_core` 契约面（`default-features = false`），入口写：

```rust
mod hello;
wbox_core::export_plugin!(hello::build);
```

`export_plugin!` 生成 `wbox_abi_version`（返回 3）/ `wbox_plugin_new` / `wbox_plugin_drop`，构造与析构都带 `catch_unwind`，对象在插件 DLL 自己的堆上释放。插件实现 `Plugin` trait 的 `bind_host(HostHandle)` 接收宿主注入的 `Arc<dyn HostApi>`，所有系统能力必须经 `HostApi` 回调（进程、管道配置、Win32 UI、原子写等）执行，不得直接 `use windows::` 或引用 `wbox_core::platform::*`。不要从旧文档复制手写导出（ABI 1）。

- 官方插件库与下载：[https://github.com/qinchangsheng123/wbox-plugins](https://github.com/qinchangsheng123/wbox-plugins)
- 规范与字段：[docs/PLUGIN-SPEC.md](docs/PLUGIN-SPEC.md)
- 图文指南：[docs/插件开发指南.html](docs/插件开发指南.html)
- 最小模板：[docs/plugin-template/](docs/plugin-template/README.md)
- 包格式：zip 根目录 `plugin.json` + 入口 DLL；`signature` 是 DLL 原始字节的 minisign 文本，由 WBOX 发布密钥签发。
