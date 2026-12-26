// 进程快照/身份数据模型与规则层（P0-1）：系统采集实现位于平台模块，
// 本模块只依赖平台 trait 与数据模型，不直接引用系统采集库或 Windows API。
// 注意：ProcEntry / ProcSnapshot 是跨 DLL ABI v2 契约，字段与布局冻结。

/// 可复用的进程快照会话契约（纯数据/trait，游离于 platform feature 之外）。
pub trait ProcSession: Send {
    fn snapshot(&mut self) -> ProcSnapshot;
}

/// 进程快照提供者契约；插件与 ABI v3 契约面不依赖任何 Windows 实现。
pub trait ProcSnapshotProvider: Send + Sync {
    fn new_session(&self) -> Option<Box<dyn ProcSession>>;
    fn take(&self) -> ProcSnapshot {
        match self.new_session() {
            Some(mut session) => session.snapshot(),
            None => ProcSnapshot { entries: Vec::new() },
        }
    }
}

#[cfg(not(feature = "platform"))]
struct EmptyProcProvider;

#[cfg(not(feature = "platform"))]
impl ProcSnapshotProvider for EmptyProcProvider {
    fn new_session(&self) -> Option<Box<dyn ProcSession>> {
        None
    }
}

/// 默认进程快照提供者：启用 platform 时走平台实现，否则回退空快照。
pub fn default_process_provider() -> &'static dyn ProcSnapshotProvider {
    #[cfg(feature = "platform")]
    {
        crate::platform::default_process_provider()
    }
    #[cfg(not(feature = "platform"))]
    {
        static PROVIDER: EmptyProcProvider = EmptyProcProvider;
        &PROVIDER
    }
}

/// 可复用的进程快照会话句柄（内部持有平台会话，不向插件暴露布局）。
pub struct ProcSystem {
    session: Box<dyn ProcSession>,
}

/// 建长期复用的进程快照会话（平台未启用/初始化失败返回 None，调用方回落到一次性 take()）。
pub fn new_system() -> Option<ProcSystem> {
    default_process_provider()
        .new_session()
        .map(|session| ProcSystem { session })
}

pub struct ProcEntry {
    pub pid: u32,
    pub name: String,
    #[allow(dead_code)]
    pub exe: Option<String>,
    /// 进程启动时间（epoch 秒，由平台采集层提供）
    pub start_time_sec: Option<u64>,
}

pub struct ProcSnapshot {
    pub entries: Vec<ProcEntry>,
}

impl ProcSnapshot {
    /// 复用同一个平台会话刷新（v0.7.10 起增量对比，避免每轮重建进程表）。
    pub fn take_with(sys: &mut ProcSystem) -> Self {
        sys.session.snapshot()
    }

    /// 一次性快照（自检 / 测试 / 不需要复用的调用点）
    pub fn take() -> Self {
        default_process_provider().take()
    }

    /// 由任意平台提供者生成快照（供规则层测试注入内存 mock 平台）。
    pub fn from_provider(provider: &dyn ProcSnapshotProvider) -> Self {
        provider.take()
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

#[cfg(test)]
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

    struct MockProvider {
        rows: Vec<(u32, String, u64)>,
    }

    struct MockSession {
        rows: Vec<(u32, String, u64)>,
    }

    impl ProcSession for MockSession {
        fn snapshot(&mut self) -> ProcSnapshot {
            ProcSnapshot {
                entries: self
                    .rows
                    .iter()
                    .map(|(pid, name, start)| ProcEntry {
                        pid: *pid,
                        name: name.clone(),
                        exe: None,
                        start_time_sec: Some(*start),
                    })
                    .collect(),
            }
        }
    }

    impl ProcSnapshotProvider for MockProvider {
        fn new_session(&self) -> Option<Box<dyn ProcSession>> {
            Some(Box::new(MockSession {
                rows: self.rows.clone(),
            }))
        }
    }

    #[test]
    fn mock_provider_feeds_rule_layer_without_os() {
        let provider = MockProvider {
            rows: vec![
                (101, "crossfire.exe".to_string(), 1_700_000_000),
                (202, "other.exe".to_string(), 1_700_000_100),
            ],
        };
        let snap = ProcSnapshot::from_provider(&provider);
        assert_eq!(snap.entries.len(), 2);
        assert_eq!(snap.count_by_name("crossfire.exe"), 1);
        assert_eq!(snap.sample(1), vec!["pid=101 name=crossfire.exe".to_string()]);
        // 核心规则可直接消费内存快照，不触达系统 API
        #[cfg(feature = "game-lib")]
        {
            let cfg = crate::config::Config::default();
            assert!(crate::game_lib::game_watch_hit(
                &cfg,
                &std::collections::HashSet::new(),
                &snap
            ));
        }
    }
}
