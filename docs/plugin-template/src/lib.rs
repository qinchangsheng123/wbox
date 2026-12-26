//! WBOX-RS 插件模板：只实现 ABI v3 导出与最小生命周期（零平台链接、HostApi 回调）。
//! 复制到 crates/plugin-hello 后可自由扩展 hello.rs。

mod hello;

// ABI v3：由宏生成 wbox_abi_version / wbox_plugin_new / wbox_plugin_drop，
// 构造和析构都带 catch_unwind，并在插件 DLL 自己的堆上释放插件对象。
wbox_core::export_plugin!(hello::build);
