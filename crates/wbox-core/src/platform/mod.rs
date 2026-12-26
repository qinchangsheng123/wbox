//! 核心平台边界（Phase 2B / P0-1）。
//!
//! 所有 Windows API / winreg / sysinfo / 磁盘与服务探测实现统一收口到本模块；
//! `procs` / `game_lib` / `gates` 等核心规则模块只依赖本模块定义的数据模型与 trait，
//! 不直接调用系统 API，因此可在无 Windows 依赖的内存 mock 平台上独立单测。

use std::path::{Path, PathBuf};

pub mod proc_win;
pub mod state;
pub mod throttle;
#[cfg(feature = "ace-service")]
pub mod ace;
#[cfg(feature = "game-lib")]
pub mod game_sys;
#[cfg(feature = "gpu")]
pub mod gpu;
#[cfg(feature = "sysinfo-procs")]
pub mod sysinfo;
#[cfg(feature = "wmi")]
pub mod wmi_events;

pub use state::{default_ace_state_source, AceStateSource};

// ---------------- 进程快照平台抽象 ----------------

use crate::procs::ProcSnapshot;

pub trait ProcSession: Send {
    fn snapshot(&mut self) -> ProcSnapshot;
}

pub trait ProcSnapshotProvider: Send + Sync {
    fn new_session(&self) -> Option<Box<dyn ProcSession>>;
    fn take(&self) -> ProcSnapshot {
        match self.new_session() {
            Some(mut session) => session.snapshot(),
            None => ProcSnapshot { entries: Vec::new() },
        }
    }
}

#[cfg(not(feature = "sysinfo-procs"))]
struct EmptyProcProvider;
#[cfg(not(feature = "sysinfo-procs"))]
struct EmptyProcSession;

#[cfg(not(feature = "sysinfo-procs"))]
impl ProcSession for EmptyProcSession {
    fn snapshot(&mut self) -> ProcSnapshot {
        ProcSnapshot { entries: Vec::new() }
    }
}

#[cfg(not(feature = "sysinfo-procs"))]
impl ProcSnapshotProvider for EmptyProcProvider {
    fn new_session(&self) -> Option<Box<dyn ProcSession>> {
        None
    }
}

/// 默认进程快照提供者：启用 sysinfo-procs 时为 sysinfo 实现，否则返回空快照。
pub fn default_process_provider() -> &'static dyn ProcSnapshotProvider {
    #[cfg(feature = "sysinfo-procs")]
    {
        static PROVIDER: sysinfo::SysinfoProvider = sysinfo::SysinfoProvider;
        &PROVIDER
    }
    #[cfg(not(feature = "sysinfo-procs"))]
    {
        static PROVIDER: EmptyProcProvider = EmptyProcProvider;
        &PROVIDER
    }
}

// ---------------- 游戏库系统探测平台抽象 ----------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegHive {
    Hkcu,
    Hklm,
}

#[derive(Clone, Debug)]
pub struct DirEntryInfo {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
}

pub trait GameLibraryPlatform: Send + Sync {
    fn registry_string(
        &self,
        hive: RegHive,
        path: &str,
        value: &str,
        view: Option<u32>,
    ) -> Option<String>;
    fn registry_subkeys(&self, hive: RegHive, path: &str, view: Option<u32>) -> Vec<String>;
    fn registry_values(
        &self,
        hive: RegHive,
        path: &str,
        view: Option<u32>,
    ) -> Vec<(String, String)>;
    fn fixed_drive_letters(&self) -> Vec<char>;
    fn read_to_string(&self, path: &Path) -> Option<String>;
    fn read_dir(&self, path: &Path) -> Vec<DirEntryInfo>;
    fn metadata_len(&self, path: &Path) -> Option<u64>;
    fn is_dir(&self, path: &Path) -> bool;
}

#[cfg(feature = "game-lib")]
pub use game_sys::default_game_library_platform;
