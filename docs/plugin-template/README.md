# WBOX-RS Rust 插件模板

最小可运行模板：`hello.rs` 演示 `Plugin` 生命周期与 ABI v3 的 `bind_host(HostHandle)`
宿主回调注入，`lib.rs` 通过 `wbox_core::export_plugin!(hello::build)` 生成 ABI v3 的三个导出符号。
插件只依赖 `wbox_core` 契约面（`default-features = false`），编译器强制零链接平台实现与 `windows`。

## 在源码仓库中使用

1. 把本目录复制到源码仓库的 `crates/plugin-hello/`。
2. 把 `Cargo.toml` 中的
   `wbox-core = { path = "../../crates/wbox-core", default-features = false }`
   改成 `wbox-core = { path = "../wbox-core", default-features = false }`。
   不要开启 `platform` 等任何 feature，也不要直接依赖 `windows` crate；需要系统能力时调用
   `HostApi` 回调（`self.host.atomic_write_bytes`、`daemon_config_get` 等），并在 `bind_host`
   中保存宿主注入的句柄。
3. 构建（模板自带 `[workspace]`，作为独立 crate 构建；要并入根 workspace 时删除该行）：

   ```powershell
   cargo build --manifest-path crates\plugin-hello\Cargo.toml --release --offline
   ```

   （与宿主相同 ABI 的 Rust 工具链/目标；当前为 Windows。）
4. `wbox_abi_version()` 必须返回 3（宿主加载器拒绝旧 ABI v2 DLL）。产物在
   `target/release/plugin_hello.dll`。把 `plugin_hello.dll` 与
   `plugin.json` 放在 zip 根目录。
5. 由 WBOX 发布流程使用发布密钥为 DLL 签名，把 minisign 文本写进
   `plugin.json` 的 `signature` 字段；然后安装：

   ```powershell
   wbox-rs.exe plugin-install hello-0.1.0.zip
   ```

## 原位构建

本目录内也可以直接 `cargo check`（模板 Cargo.toml 默认指向
`../../crates/wbox-core`，即源码仓库的 crates 目录）。复制到 `crates/` 后按上面
第 2 步调整路径。

完整字段和 ABI 契约见同包 `PLUGIN-SPEC.md` 与 `插件开发指南.html`。
