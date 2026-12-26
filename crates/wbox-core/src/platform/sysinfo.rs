//! sysinfo 进程快照采集平台实现（P0-1：从 procs.rs 规则层迁出）。

use super::{ProcSession, ProcSnapshotProvider};
use crate::procs::{ProcEntry, ProcSnapshot};
use ::sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

pub struct SysinfoProvider;

pub struct SysinfoSession {
    sys: System,
}

impl SysinfoSession {
    fn new() -> Option<Self> {
        System::new().ok().map(|sys| SysinfoSession { sys })
    }

    fn snapshot_inner(&mut self) -> ProcSnapshot {
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
        );
        let entries = self
            .sys
            .processes()
            .iter()
            .map(|(pid, p)| ProcEntry {
                pid: pid.as_u32(),
                name: p.name().to_string_lossy().to_lowercase(),
                exe: p.exe().map(|e| e.to_string_lossy().to_string()),
                start_time_sec: Some(p.start_time()),
            })
            .collect();
        ProcSnapshot { entries }
    }
}

impl ProcSession for SysinfoSession {
    fn snapshot(&mut self) -> ProcSnapshot {
        self.snapshot_inner()
    }
}

impl ProcSnapshotProvider for SysinfoProvider {
    fn new_session(&self) -> Option<Box<dyn ProcSession>> {
        SysinfoSession::new().map(|s| Box::new(s) as Box<dyn ProcSession>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysinfo_provider_snapshot_contains_self() {
        let snap = SysinfoProvider.take();
        assert!(!snap.entries.is_empty(), "系统至少有一个进程");
        assert!(
            snap.entries.iter().any(|e| e.name.contains("wbox")),
            "快照应包含测试进程自身"
        );
    }
}
