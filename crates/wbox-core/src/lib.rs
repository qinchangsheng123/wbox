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
pub mod host_api;
#[cfg(feature = "platform")]
pub mod platform;
pub mod plugin;
pub mod procs;
pub mod win_util;

// Phase 2B / P0-1：平台实现统一位于 platform 模块；仅在宿主 platform feature 下编译。
#[cfg(all(feature = "platform", feature = "ace-service"))]
pub use platform::ace;
#[cfg(all(feature = "platform", feature = "gpu"))]
pub use platform::gpu;
#[cfg(feature = "platform")]
pub use platform::proc_win;
#[cfg(feature = "platform")]
pub use platform::throttle;
#[cfg(all(feature = "platform", feature = "wmi"))]
pub use platform::wmi_events;
