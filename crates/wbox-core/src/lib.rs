//! wbox-core：守护内核与插件共享的类型与设施（workspace lib）。
//! 插件 cdylib 只依赖本 crate——Plugin trait / TickEnv / Config 跨 DLL 边界的
//! 布局一致性由「同一 rustc + 同一版本 core」保证，加载器用 abi::ABI_VERSION 把关。
#![recursion_limit = "512"]

pub mod abi;
#[cfg(feature = "ace-service")]
pub mod ace;
pub mod config;
pub mod config_schema;
pub mod events;
#[cfg(feature = "game-lib")]
pub mod game_lib;
pub mod gates;
#[cfg(feature = "gpu")]
pub mod gpu;
pub mod linkage;
pub mod plugin;
pub mod plugin_versions;
pub mod proc_win;
pub mod procs;
pub mod throttle;
pub mod win_util;
#[cfg(feature = "wmi")]
pub mod wmi_events;
