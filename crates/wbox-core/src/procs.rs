// 进程快照/身份：替代 guard_core.snapshot() / popup_guard.enum_procs() / ace_native.process_age_sec() 三套重复实现
// crate: sysinfo（GuillaumeGomez/sysinfo，2.7k stars，活跃维护）

#[cfg(feature = "sysinfo-procs")]
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// 建长期复用的 System 实例（失败返回 None，调用方回落到一次性 take()）
#[cfg(feature = "sysinfo-procs")]
pub fn new_system() -> Option<System> {
    System::new().ok()
}

pub struct ProcEntry {
    pub pid: u32,
    pub name: String,
    #[allow(dead_code)]
    pub exe: Option<String>,
    /// 进程启动时间（epoch 秒，sysinfo::Process::start_time）
    pub start_time_sec: Option<u64>,
}

pub struct ProcSnapshot {
    pub entries: Vec<ProcEntry>,
}

impl ProcSnapshot {
    /// 复用同一个 System 实例刷新（v0.7.10）：原实现每轮 `System::new()` 重建全部
    /// 内部结构 + 全量 refresh，空闲 2s 一拍时实测拖到 ~4% CPU。复用后 sysinfo 只做
    /// 增量对比，进程表 142 项的开销回到噪声级。第二个参数 true = 移除已死进程。
    #[cfg(feature = "sysinfo-procs")]
    pub fn take_with(sys: &mut System) -> Self {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
        );
        let entries = sys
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

    /// 一次性快照（自检 / 测试 / 不需要复用的调用点）
    #[cfg(feature = "sysinfo-procs")]
    pub fn take() -> Self {
        let mut sys = match System::new() {
            Ok(s) => s,
            Err(_) => return ProcSnapshot { entries: Vec::new() },
        };
        Self::take_with(&mut sys)
    }

    pub fn count_by_name(&self, exe_lower: &str) -> usize {
        self.entries.iter().filter(|e| e.name == exe_lower).count()
    }

    pub fn sample(&self, n: usize) -> Vec<String> {
        self.entries
            .iter()
            .take(n)
            .map(|e| format!("pid={} name={}", e.pid, e.name))
            .collect()
    }
}

#[cfg(all(test, feature = "sysinfo-procs"))]
mod tests {
    use super::*;

    #[test]
    fn snapshot_nonempty_and_finds_self() {
        let s = ProcSnapshot::take();
        assert!(!s.entries.is_empty(), "系统至少有一个进程");
        // 自身一定在快照里（测试二进制名含 wbox）
        let self_found = s.entries.iter().any(|e| e.name.contains("wbox"));
        assert!(self_found, "快照应包含测试进程自身");
    }

    #[test]
    fn count_by_name_zero_for_nonsense() {
        let s = ProcSnapshot::take();
        assert_eq!(s.count_by_name("definitely_not_a_process_xyz.exe"), 0);
    }
}
