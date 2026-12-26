//! wbox-core：守护内核与插件共享的类型与设施（workspace lib）。
//! 插件 cdylib 只依赖本 crate——Plugin trait / TickEnv / Config 跨 DLL 边界的
//! 布局一致性由「同一 rustc + 同一版本 core」保证，加载器用 abi::ABI_VERSION 把关。
#![recursion_limit = "512"]

pub mod abi;
pub mod config;
pub mod config_schema;
pub mod events;
#[cfg(feature = "game-lib")]
pub mod game_lib;
pub mod gates;
pub mod linkage;
pub mod platform;
pub mod plugin;
pub mod plugin_versions;
pub mod procs;
pub mod win_util;

// Phase 2B / P0-1：平台实现统一位于 platform 模块；保留根路径 re-export 兼容既有宿主/插件。
#[cfg(feature = "ace-service")]
pub use platform::ace;
#[cfg(feature = "gpu")]
pub use platform::gpu;
pub use platform::proc_win;
pub use platform::throttle;
#[cfg(feature = "wmi")]
pub use platform::wmi_events;
