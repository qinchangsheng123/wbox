# wbox-rs

WBOX（僚机）的纯 Rust 重写版：Windows x64、纯 Rust DLL 插件、minisign 签名；不提供普通用户模式。

- 当前版本：**v1.0.0-rc.19**（插件 **ABI v3**）
- 官方插件库（独立仓库）：[qinchangsheng123/wbox-plugins](https://github.com/qinchangsheng123/wbox-plugins)
- 插件功能说明（纯文本）：[docs/插件功能说明.txt](docs/插件功能说明.txt)

> 本仓库是公开源码快照，已清理本机路径；内部开发、审查和部署记录不包含在此仓库中。
> `config.json` 和部分工具脚本里的路径为示例值，使用前请改成你自己的环境路径。

## 主要特性（v1.0.0-rc.19）

- **四层解耦架构**：运行时按核心层（`crates/wbox-core` 规则、配置与宿主治理）、插件层（ABI v3 纯回调）、面板层（`src/gui_cpui` CPUI 面板与 `registry.rs`/`store.rs`）、平台层（`crates/wbox-core/src/platform` 与 `src/platform` 的 Win32/WMI/管道/任务封装）组织，依赖只能上层指向下层；完整层职责、依赖矩阵与受控边界见 [AGENTS.md](AGENTS.md)。
- **插件 ABI v3**：宿主与插件之间使用 `HostApi` 回调契约（`HostHandle = Arc<dyn HostApi>`）。8 个官方插件只依赖 `wbox_core` 的契约面（`default-features = false`），编译期零链接 `wbox_core::platform::*` 与 `windows` crate；旧 ABI v2 插件会被加载器明确拒绝。
- **无感托盘残影清理**：守护在游戏会话结束回到空闲后，对经典任务栏 `ToolbarWindow32` 读取 `TBBUTTON`/`TRAYDATA`，仅对已失效句柄调用 `Shell_NotifyIconW(NIM_DELETE)` 清除小飞机/GamePP 等关闭后遗留的通知区死图标，全程不移动鼠标；找不到经典通知栏或删除失败时自动回退到带空闲与代际保护的光标扫描。
- **守护离线受控边界**：守护未运行时，面板配置补丁经核心 `wbox_core::config::apply_config_patch` 校验修正并原子落盘；面板插件清单经 `registry::load_for_panel` 只读回退复用与守护相同的 `build_plugin_metadata`，继续展示本地已安装插件与启用状态；权限拒绝、管道忙、超时、非法响应或命令级失败一律严格报错且不回退。
- **其余能力**：会话/ACE 闸门与限速、策略化优雅关闭联动、弹窗提前拦截、桌面监控悬浮窗、按需本地 AI、夜间任务后自动关机、关机前并行清空回收站、CPUI 设置面板与皮肤、事务化安装器与诊断打包。

## 主要组件

- 守护进程：游戏会话联动、ACE 防护、插件宿主与热重载、托盘、诊断。
- 设置面板：CPUI 风格设置窗口、插件安装/开关、配色与皮肤。
- 安装器：版本目录、校验链、计划任务与快捷方式；`wbox_setup` 自解压安装入口（默认安装根 `%ProgramFiles%\WBOX`，支持 `/DIR=` 显式指定；安装时收紧 `bin/` NTFS ACL）。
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
$env:PATH = 'C:\msys64\mingw64\bin;' + (Join-Path $env:USERPROFILE '.cargo\bin') + ';' + (Join-Path $PWD 'tools\mingw-bin') + ';' + $env:PATH
$env:RUSTFLAGS = '-C linker=C:/msys64/mingw64/bin/x86_64-w64-mingw32-gcc.exe'
$env:CARGO_TARGET_DIR = (Join-Path $PWD 'target\build')

cargo test --workspace --offline
cargo build --release --offline
```

模板与插件必须使用同一把 `wbox_core` 和同一 Rust 工具链/目标编译。

## 插件签名与公开发布说明

### 签名校验（默认强制）

- 当前版本**默认仅加载官方 minisign 签名插件包**：`wbox_core` 内置发布公钥，`plugin.json.signature` 必须是入口 DLL 原始字节的 minisign 签名；未签名、缺少 `signature` 字段、被篡改或使用其他密钥签名的 zip/DLL 在加载与安装时一律拒载/拒装，不会进入 `libloading`。
- 高风险可选开关：`config.json` 顶层布尔键 `allow_unsigned_plugins`（默认 `false`）。仅当显式设为 `true` 时，宿主/安装器才放行未签名或验签失败的插件，并在日志写入 `[WARN] allow_unsigned_plugins=true ...` 审计告警；可在设置面板「运行与健康」中开启（开启前必须确认高风险提示，取消则保持关闭）。
- 开启该开关**不会**关闭 Zip-Slip 路径校验、包体积/条目数/解压总量上限、插件看门狗隔离与配置 schema 校验，但不再验证插件发布者身份；仅在你完全信任插件来源时临时开启，用后请关闭。默认推荐保持 `false`。
- 安装器/官方发布仍使用 `release.json` 清单、exe/插件 SHA-256 与 minisign 全链校验（`wbox_installer verify`），不受该开发态高风险开关影响。

### Windows SmartScreen 提示与文件核验

- 本项目未购买商业 Authenticode 代码签名证书，直接下载的 `WBOX-RS-v<版本>-Setup.exe` 首次运行可能触发 Windows SmartScreen 提示（“Windows 已保护你的电脑”）。这是无商业证书时的常见提示，并非签名校验失败的替代判断。
- 请只从官方发布页下载，并用随发布产出的 `SHA256SUMS.txt` 核对文件（PowerShell）：

```powershell
Get-FileHash -Algorithm SHA256 .\WBOX-RS-v1.0.0-rc.19-Setup.exe
Get-FileHash -Algorithm SHA256 .\WBOX-RS-v1.0.0-rc.19.zip
Get-Content .\SHA256SUMS.txt
```

- 确认 `Get-FileHash` 输出的哈希与 `SHA256SUMS.txt` 中对应文件一致后，再选择“仍要运行”；若不一致请删除文件并重新从官方渠道下载，不要关闭系统安全防护。

### 自动发布工作流（草案）

- `.github/workflows/release.yml` 为 `workflow_dispatch` 手动触发草案：串联离线测试、8 插件离线 `cargo check`、release 构建、通过仓库 Secret `WBOX_MINISIGN_KEY_B64` 写入临时签名私钥、`tools/package_plugins.py` 签 8 个插件 zip、`tools/release-pack.ps1` 生成 bundle、打包外部 zip 与 `Setup.exe`，并输出覆盖发布文件的 `SHA256SUMS.txt`；`if: always()` 清理临时私钥。
- 私钥只从 GitHub Secret 注入临时文件，绝不入库或回写仓库；`tools/minisign.key` 被 `.gitignore` 忽略且零追踪。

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
- 包格式：zip 根目录 `plugin.json` + 入口 DLL；`signature` 是 DLL 原始字节的 minisign 文本，由 WBOX 发布密钥签发（默认强制；`allow_unsigned_plugins` 高风险开关见上）。
