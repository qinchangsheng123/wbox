//! afterburner 插件 cdylib：zip 包形态的 Rust 插件。
//! ABI 契约见 wbox-core::abi（ABI v3 HostApi 回调，由 export_plugin! 统一生成跨 FFI 入口）。

mod linkage;
mod afterburner;

wbox_core::export_plugin!(afterburner::build);
