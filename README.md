# wbox-rs

WBOX（僚机）的纯 Rust 重写版：Windows x64、纯 Rust DLL 插件、minisign 签名；不提供普通用户模式。

- 当前版本：**v1.0.0-rc.13**（插件 **ABI v2**）
- 官方插件库（独立仓库）：[qinchangsheng123/wbox-plugins](https://github.com/qinchangsheng123/wbox-plugins)
- 插件功能说明（纯文本）：[docs/插件功能说明.txt](docs/插件功能说明.txt)

> 本仓库是公开源码快照，已清理本机路径；内部开发、审查和部署记录不包含在此仓库中。
> `config.json` 和部分工具脚本里的路径为示例值，使用前请改成你自己的环境路径。

## 主要组件

- 守护进程：游戏会话联动、ACE 防护、插件宿主与热重载、托盘、诊断。
- 设置面板：CPUI 风格设置窗口、插件安装/开关、配色与皮肤。
- 安装器：版本目录、校验链、计划任务与快捷方式；`wbox_setup` 自解压安装入口。
- 8 个官方插件：`ace`、`afterburner`、`desktop_hud`、`gamepp`、`idle_shutdown`、`local_ai`、`popup`、`shutdown_bin`。
  插件源码在本仓库 `crates/plugin-*`，已签名 zip 包和下载见独立插件库。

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
| `src/` | 宿主：`main.rs`、`tray.rs`、单实例/管道、安装器与 `guardctl` |
| `src/gui_cpui/` | CPUI 设置面板（`widgets/titlebar/list/settings/icons.rs` 拆分） |
| `src/bin/` | `wbox_installer`、`wbox_setup` 等独立入口 |
| `crates/wbox-core/` | 配置、闸门、插件宿主与 ABI、日志、进程、WMI、限速等共享内核 |
| `crates/plugin-*/` | 8 个官方插件的 Rust DLL 源码 |
| `docs/` | [插件规范](docs/PLUGIN-SPEC.md)、[插件开发指南](docs/插件开发指南.html)、可复制模板、[插件功能说明](docs/插件功能说明.txt) |
| `tools/` | 发布打包、插件签名、校验与测试辅助脚本（路径为示例，按本机环境调整） |
| `assets/`、`skins/`、`resources/` | 图标、皮肤与构建资源 |
| `vendor/` | 离线构建用 crate 依赖 |

## 插件开发

自 `v1.0.0-rc.13` 起二进制 ABI 为 **2**。插件只写：

```rust
mod hello;
wbox_core::export_plugin!(hello::build);
```

`export_plugin!` 生成 `wbox_abi_version` / `wbox_plugin_new` / `wbox_plugin_drop`，构造与析构都带 `catch_unwind`，对象在插件 DLL 自己的堆上释放。不要从旧文档复制手写导出（ABI 1）。

- 官方插件库与下载：[https://github.com/qinchangsheng123/wbox-plugins](https://github.com/qinchangsheng123/wbox-plugins)
- 规范与字段：[docs/PLUGIN-SPEC.md](docs/PLUGIN-SPEC.md)
- 图文指南：[docs/插件开发指南.html](docs/插件开发指南.html)
- 最小模板：[docs/plugin-template/](docs/plugin-template/README.md)
- 包格式：zip 根目录 `plugin.json` + 入口 DLL；`signature` 是 DLL 原始字节的 minisign 文本，由 WBOX 发布密钥签发。
