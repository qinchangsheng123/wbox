# WBOX-RS 插件规范（Rust DLL / minisign）

适用版本：WBOX-RS 1.0.0-rc.17+（内核 ABI 3）。本规范只描述 **纯 Rust 插件**。
Python 插件、Python 面板和普通用户模式不在本产品的支持范围内。

## 1. 包格式

插件是一个 `.zip` 文件，根目录至少包含：

```
plugin.json
plugin_xxx.dll
```

- `plugin.json` 是 UTF-8 JSON 清单。
- 入口 DLL 必须位于 zip 根目录（不能套一层目录），文件名与清单的 `entry` 一致。
- zip 不能包含 `..`、绝对路径或符号链接条目；加载器会拒绝不安全路径。
- 插件包安装到 `plugins/` 后，由守护进程解压到 `plugins/cache/<zip 文件名>/` 并加载。
- 安装命令：`wbox-rs.exe plugin-install <插件.zip>`，或使用设置页「安装插件…」。
  安装/卸载后守护进程会收到热重载标记；重启守护进程也会生效。

## 2. Rust ABI

ABI 版本由 `wbox_core::abi::ABI_VERSION` 定义，当前为 **3**。请使用宿主提供的
`wbox_core::export_plugin!` 宏统一生成 ABI v3 的三个导出符号，不要手写这些符号
（ABI v1 的旧模板已废弃）：

```rust
mod hello;

wbox_core::export_plugin!(hello::build);
```

宏会生成 `wbox_abi_version`、`wbox_plugin_new` 与 `wbox_plugin_drop`：

- `wbox_abi_version` 返回 `wbox_core::abi::ABI_VERSION`（当前 3）；
- `wbox_plugin_new` 在 `catch_unwind` 中构造插件，失败时返回空指针；
- `wbox_plugin_drop` 在 `catch_unwind` 中于插件 DLL 自己的堆上释放对象：
  内核把 `wbox_plugin_new` 的返回指针当作 `Box<dyn Plugin>` 的裸指针
  （即 `Box<Box<dyn Plugin>>::into_raw` 的结果，指针类型为 `*mut Box<dyn Plugin>`），
  由加载器持有的 `DllPlugin` 在卸载前调用该 DLL 的 `wbox_plugin_drop`。因此先 Drop 宿主、
  再释放 DLL 的顺序是 ABI v3 的契约，不能改成在宿主堆上 `Box::from_raw`。

加载器先校验 ABI 版本，再校验 DLL 签名，两者任一失败都只拒绝该插件，不阻止内核启动。
同一 DLL 必须整体用同一批次的 `wbox-core` 重新编译；旧 ABI v1 / ABI v2 的 DLL 会被明确拒绝。
插件 Cargo 必须使用 `wbox-core = { path = "...", default-features = false }`，编译期零链接
`wbox_core::platform::*` 与 `windows` crate；需要系统能力时经 `HostApi` 回调调用。

## 3. Plugin trait

```rust
pub trait Plugin: Send {
    fn id(&self) -> &'static str;
    fn version(&self) -> &'static str { /* 内置插件表 */ }
    fn enabled(&self) -> bool;
    fn bind_host(&mut self, host: HostHandle) {}
    fn on_config(&mut self, cfg: &Config);
    fn on_session(&mut self, ev: SessionEvent, env: &mut TickEnv);
    fn on_tick(&mut self, env: &mut TickEnv);
    fn on_start(&mut self, _env: &mut TickEnv) {}
    fn on_exit(&mut self, _reason: &str, _log: &dyn Fn(&str)) {}
}
```

- 第三方插件的 `id` 不在内置版本表里，默认 `version()` 会返回 `0.0.0`；
  请像模板一样覆盖它，返回清单中的版本号。
- `on_config` 在加载、配置变更与热重载后调用；`on_start` 在守护启动阶段调用；
  `on_session` 接收 `Start` / `Resume` / `End`；`on_tick` 按 tick 轮询。
- `on_exit` 必须尽快返回，契约与内置插件相同（不得超过 2 秒）。
- 所有钩子都由内核 `catch_unwind` 隔离，单个插件 panic 不会终止守护进程；
  但请自行避免在钩子中阻塞或长时间持锁。
- 插件可以创建线程，但窗口、COM、定时器、文件句柄等生命周期责任由插件自行管理。

## 4. 清单字段

```json
{
  "id": "hello",
  "name": "你好插件",
  "version": "0.1.0",
  "api": 1,
  "icon": "pulse",
  "order": 900,
  "home": false,
  "toggle": [],
  "requires_admin": false,
  "publisher": "Your Name",
  "homepage": "https://example.com/hello",
  "permissions": [],
  "tip": "一个最小的 Rust 插件示例。",
  "description": "演示插件生命周期。",
  "settings": [],
  "config": { "keys": [] },
  "entry": "plugin_hello.dll",
  "signature": "<minisign 文本签名，签发时填写>"
}
```

字段说明（未列出的字段由加载器忽略；缺失元数据时 GUI 使用空值）：

| 字段 | 含义 |
|---|---|
| `id`、`entry`、`signature` | 加载器必读；`entry` 是 zip 根目录中的 DLL 文件名 |
| `version` | 清单版本；日志与安装记录使用它，DLL 的 `Plugin::version()` 也应返回同值 |
| `name`、`tip`、`description`、`publisher`、`homepage`、`permissions` | 面板展示/来源确认信息 |
| `icon`、`order`、`home` | 面板图标与排序提示；`home` 保留给正式版兼容字段 |
| `toggle`、`settings`、`config.keys` | 面板配置绑定元数据；未识别的键不会凭空生成内核配置字段 |
| `requires_admin` | 安装前来源确认提示用 |
| `api` | 清单结构版本，当前仍为 1；它与二进制 ABI（当前为 3）是两回事，实际 ABI 以 DLL 的 `wbox_abi_version` 为准 |

## 5. 签名（强制）

加载器内置发布公钥（`src/plugin_sign.rs` 的 `PLUGIN_PUBKEY_B64`），
清单中的 `signature` 必须是 **入口 DLL 原始字节** 的标准 minisign 文本签名：

- 只接受内置发布公钥签发的包；第三方**不能**用自己的密钥直接自签名进入当前内核。
- 官方/第三方插件包须由 WBOX 发布流程审核并使用发布密钥签名。
- 签名覆盖 DLL 原始字节；修改 DLL、替换 DLL 或不带 `signature` 都会被拒绝。
- 发布/签名工具在本仓库 `tools/`；私钥不在客户端分发。
- 当前加载器不信任 zip 内其他文件，清单本身不单独签名。

> 设计取舍：Rust DLL + minisign 是封闭的官方签名生态；不提供 Python 运行时。

## 6. 构建与打包

插件必须与宿主使用同一 `wbox-core` ABI **和兼容的 Rust 工具链/目标**
（当前 `x86_64-pc-windows-gnu` 或同一 MSVC ABI 目标）构建；跨 Rust 版本混用
`dyn Plugin` 跨 DLL vtable 可能直接崩溃。ABI 版本变化时加载器会拒绝。

模板位于 `docs/plugin-template/`，演示:

1. 复制目录到源码仓库 `crates/plugin-hello/`；把 `Cargo.toml` 中的
   `wbox-core` 路径从 `../../crates/wbox-core` 调整为 `../wbox-core`。模板自带
   `[workspace]`，作为独立 crate 构建；如需并入根 workspace，删除该行。
2. 构建：`cargo build --manifest-path crates\plugin-hello\Cargo.toml --release --offline`
   （或进入 `crates/plugin-hello` 后 `cargo build --release --offline`）。
3. 把 `plugin.json` 的 `entry` 指向生成的 DLL，将 DLL 与清单放在 zip 根目录。
4. 由 WBOX 发布流程签名并把 minisign 文本写进清单 `signature`。
5. `wbox-rs.exe plugin-install hello-0.1.0.zip` 或设置页安装。

第三方插件可以安装自己的额外 Rust crate 依赖，但必须保持许可证兼容，
不得在钩子内修改 WBOX 核心文件或绕过签名链。

## 7. 生命周期与限制

- `Settings`/`toggle` 的配置绑定目前面向内核已有配置键；第三方自定义的新键不会
  自动成为 `Config` 字段，需要插件自行从 `env.app_dir` 读取自己的文件。
- 插件线程没有自动回收保证；`on_exit` 应通知自己启动的线程退出。
- 不允许在包中分发 Python；`.py` 不在插件入口契约内。
- 每个插件包中只能有一个入口 DLL，`entry` 字段必须显式填写。
