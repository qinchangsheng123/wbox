//! WBOX-RS 插件模板：只实现 ABI v2 导出与最小生命周期。
//! 复制到 crates/plugin-hello 后可自由扩展 hello.rs。

mod hello;

// ABI v2：由宏生成 wbox_abi_version / wbox_plugin_new / wbox_plugin_drop，
// 构造和析构都带 catch_unwind，并在插件 DLL 自己的堆上释放插件对象。
wbox_core::export_plugin!(hello::build);
