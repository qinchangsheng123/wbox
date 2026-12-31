// 通用联动插件：游戏 ↔ 单个外部程序（MSI Afterburner / GamePP 共用一套所有权语义）
// 对齐 WBOX afterburner v2.2.1 / gamepp v1.x 的核心语义：
//   - 只管「自己拉起的」进程：pid + 创建时刻双确认（pid 会被系统复用）
//   - 开局时目标已在跑 -> 不接管，退出时不关
//   - 会话中目标意外退出 -> relaunch_sec 后自动重开（0 = 本局不再重开）
//   - 会话彻底结束 -> close_wait_sec 后先 WM_CLOSE，3 秒后还活着且 force_close 才终止
//   - 家族进程清理受 spec.manage_family 与配置 manage_family 共同控制（仅关本局新出现的，基线绝不碰）
//   - 关闭等待期间回到游戏 -> 取消关闭
//   - 启动失败 60 秒内不重试，避免每局刷日志

use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use wbox_core::config::{Config, LinkageConf};
use wbox_core::host_api::{HostHandle, NullHost};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct LinkageSpec {
    pub id: &'static str,
    /// 插件版本号（由各插件 crate 独立指定，保障独立升版）
    pub version: &'static str,
    /// 目标进程名（小写）
    pub names: &'static [&'static str],
    /// 关闭时是否允许连带清理「本局新出现的」家族进程（实际开关还受配置 manage_family 约束）
    pub manage_family: bool,
}

struct Owned {
    pid: u32,
    created: Option<u64>,
}

/// 关闭阶段：Idle → WmClose（已发 WM_CLOSE）→ Force（等 close_wait_sec 后终止幸存者）→ Idle
enum CloseStage {
    None,
    WmCloseSent { at: Instant, family: Vec<(u32, Option<u64>)> },
}

pub struct Linkage {
    spec: LinkageSpec,
    conf: LinkageConf,
    owned: Option<Owned>,
    launched_pid: Option<u32>,
    pending_identify: bool,
    /// 拉起后等待识别的起点（超时视为启动失败，安排重开）
    identify_since: Option<Instant>,
    family_baseline: HashSet<u32>,
    family_names_lower: Vec<String>,
    relaunch_at: Option<Instant>,
    close_wait_until: Option<Instant>,
    close_stage: CloseStage,
    last_launch_fail: Option<Instant>,
    host: HostHandle,
}

/// 拉起后等待目标进程出现的超时（秒）；生产版靠「会话中目标不在跑就重试」达到同等效果
const IDENTIFY_TIMEOUT_SEC: u64 = 30;

impl Linkage {
    pub fn new(spec: LinkageSpec) -> Self {
        Linkage {
            spec,
            conf: LinkageConf::default(),
            owned: None,
            launched_pid: None,
            pending_identify: false,
            identify_since: None,
            family_baseline: HashSet::new(),
            family_names_lower: Vec::new(),
            relaunch_at: None,
            close_wait_until: None,
            close_stage: CloseStage::None,
            last_launch_fail: None,
            host: Arc::new(NullHost),
        }
    }

    fn name_hit(&self, snapshot: &wbox_core::procs::ProcSnapshot) -> bool {
        self.spec.names.iter().any(|n| snapshot.count_by_name(n) > 0)
    }

    /// pid + 创建时刻双确认；pid 被系统复用（创建时刻变了）即视为丢失
    fn find_owned(&self, snapshot: &wbox_core::procs::ProcSnapshot) -> Option<Owned> {
        let owned = self.owned.as_ref()?;
        for e in &snapshot.entries {
            if e.pid == owned.pid && self.spec.names.iter().any(|n| *n == e.name) {
                return match (owned.created, e.start_time_sec) {
                    (Some(want), Some(have)) if want != have => None,
                    _ => Some(Owned { pid: e.pid, created: e.start_time_sec }),
                };
            }
        }
        None
    }

    fn pname(&self) -> &'static str {
        if self.spec.id == "gamepp" { "游戏加加" } else { "小飞机" }
    }

    /// 生产插件的路径探测：已运行进程 → 盘符常见目录（移除过时双斜杠路径）
    fn detect_path(&self, env: &TickEnv) -> Option<String> {
        for e in &env.snapshot.entries {
            if self.spec.names.iter().any(|n| e.name.eq_ignore_ascii_case(n)) {
                if let Some(exe) = &e.exe {
                    if !exe.is_empty() && std::path::Path::new(exe).exists() {
                        return Some(exe.clone());
                    }
                }
            }
        }
        let rels: &[&str] = if self.spec.id == "gamepp" {
            &[
                r"Program Files (x86)\GamePP\GamePP.exe",
                r"Program Files\GamePP\GamePP.exe",
                r"gamepp\GamePP\GamePP.exe",
                r"GamePP\GamePP.exe",
            ]
        } else {
            &[
                r"Program Files\MSI Afterburner\MSIAfterburner.exe",
                r"Program Files (x86)\MSI Afterburner\MSIAfterburner.exe",
                r"jk\MSI Afterburner\MSIAfterburner.exe",
                r"MSI Afterburner\MSIAfterburner.exe",
            ]
        };
        for drv in ["C", "D", "E", "F", "G"] {
            for rel in rels {
                let p = format!("{}:\\{}", drv, rel);
                if std::path::Path::new(&p).exists() {
                    return Some(p);
                }
            }
        }
        None
    }

    fn try_launch(&mut self, env: &mut TickEnv) {
        if let Some(t) = self.last_launch_fail {
            if env.now.saturating_duration_since(t) < Duration::from_secs(60) {
                return;
            }
        }
        if self.conf.path.is_empty() {
            if let Some(found) = self.detect_path(env) {
                env.log.write(self.spec.id, &format!("自动找到{}：{}", self.pname(), found));
                self.conf.path = found;
            } else {
                env.log.write(self.spec.id, "未配置目标程序路径，且自动查找失败，跳过启动");
                self.last_launch_fail = Some(env.now);
                return;
            }
        }
        match self.host.proc_launch(&self.conf.path, &self.conf.args) {
            Ok(pid) => {
                env.log.write(
                    self.spec.id,
                    &format!("{}已启动，pid={}（{}）", self.pname(), pid, self.conf.path),
                );
                self.launched_pid = Some(pid);
                self.pending_identify = true;
                self.identify_since = Some(env.now);
                self.last_launch_fail = None;
            }
            Err(e) => {
                env.log.write(self.spec.id, &format!("启动失败: {}", e));
                self.last_launch_fail = Some(env.now);
            }
        }
    }

    fn family_pids_new(&self, snapshot: &wbox_core::procs::ProcSnapshot) -> Vec<(u32, Option<u64>)> {
        if !self.conf.manage_family || !self.spec.manage_family {
            return Vec::new();
        }
        let fam = &self.family_names_lower;
        snapshot
            .entries
            .iter()
            .filter(|e| fam.iter().any(|n| *n == e.name) && !self.family_baseline.contains(&e.pid))
            .map(|e| (e.pid, e.start_time_sec))
            .collect()
    }

    fn pid_matches_created(&self, pid: u32, expected: Option<u64>) -> bool {
        let Some(want) = expected else {
            return false;
        };
        let Some(have) = self.host.proc_created_sec(pid) else {
            return false;
        };
        have.abs_diff(want) <= 2
    }

    fn reset_session_state(&mut self) {
        self.owned = None;
        self.launched_pid = None;
        self.pending_identify = false;
        self.identify_since = None;
        self.relaunch_at = None;
        self.close_wait_until = None;
        self.close_stage = CloseStage::None;
    }
}

impl Plugin for Linkage {
    fn id(&self) -> &'static str {
        self.spec.id
    }

    fn version(&self) -> &'static str {
        self.spec.version
    }

    fn enabled(&self) -> bool {
        self.conf.enabled
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn on_config(&mut self, cfg: &Config) {
        let mut conf = cfg.linkage(self.spec.id).clone();
        // 家族清理开关同时受 spec.manage_family 与配置 manage_family 约束
        conf.manage_family = conf.manage_family && self.spec.manage_family;
        // 生产 gamepp 没有 ab_relaunch_sec：中途退出本次不再拉起
        if self.spec.id == "gamepp" { conf.relaunch_sec = 0; }
        // R10/P-B5：热禁用时清理挂起中的重开/关闭/识别定时器，防止日后重启用误触发陈旧动作
        if !conf.enabled {
            self.pending_identify = false;
            self.identify_since = None;
            self.relaunch_at = None;
            self.close_wait_until = None;
            self.close_stage = CloseStage::None;
        }
        self.family_names_lower = conf.processes.iter().map(|s| s.to_lowercase()).collect();
        self.conf = conf;
    }

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        // 守护退出或热重载时顺手发 WM_CLOSE 收尾己方拉起的目标，避免宽限期内遗留
        let mut pids = Vec::new();
        if let Some(o) = &self.owned {
            pids.push(o.pid);
        } else if let Some(pid) = self.launched_pid {
            pids.push(pid);
        }
        if let CloseStage::WmCloseSent { family, .. } = &self.close_stage {
            for (pid, created) in family {
                if self.pid_matches_created(*pid, *created) {
                    pids.push(*pid);
                }
            }
        }
        if !pids.is_empty() {
            let fc = self.host.proc_close_windows_of_pids(&pids);
            log(&format!("守护退出收尾：向 {} 发送 WM_CLOSE x{}", self.pname(), fc));
        }
        self.reset_session_state();
    }

    fn on_session(&mut self, ev: SessionEvent, env: &mut TickEnv) {
        match ev {
            SessionEvent::Start => {
                // 本局起点：家族基线（基线里原本就在跑的绝不碰）
                self.family_baseline.clear();
                if self.conf.manage_family {
                    let fam = &self.family_names_lower;
                    for e in &env.snapshot.entries {
                        if fam.iter().any(|n| *n == e.name) {
                            self.family_baseline.insert(e.pid);
                        }
                    }
                }
                self.reset_session_state();
                if self.name_hit(env.snapshot) {
                    env.log.write(self.spec.id, &format!("{}已在运行（非本插件启动），本次不接管，退出时不关闭", self.pname()));
                    return;
                }
                self.try_launch(env);
            }
            SessionEvent::Resume => {
                // 宽限期内闪断重进（对齐生产 on_session_resume）：沿用当前
                // 会话与小飞机——不重拍家族基线、不重置会话状态、不重启。
                env.log.write(self.spec.id, "游戏进程在宽限期内恢复，沿用当前会话");
            }
            SessionEvent::End => {
                // 游戏结束取消挂起中的重启，避免游戏退出后仍把目标拉起
                self.relaunch_at = None;
                if self.owned.is_some() || self.pending_identify {
                    // v2.3.0 对齐：退出宽限由内核 exit_grace_sec 控制，End 时留 2s 防闪断缓冲即发 WM_CLOSE，
                    // 再按 close_wait_sec（对齐 plugin.json）决定强杀等待窗口。
                    let pre_wait = Duration::from_secs(2);
                    self.close_wait_until = Some(env.now + pre_wait);
                    env.log.write(
                        self.spec.id,
                        &format!("会话结束，2s 后发送关闭请求（强杀等待 {}s）", self.conf.close_wait_sec.max(1)),
                    );
                }
            }
        }
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        // 1) 识别刚拉起的进程：优先匹配 launch() 返回的 PID，兼容启动器转交再按名回退
        if self.pending_identify && self.owned.is_none() {
            let mut found = false;
            let exact = self.launched_pid.and_then(|lpid| {
                env.snapshot
                    .entries
                    .iter()
                    .find(|e| e.pid == lpid && self.spec.names.iter().any(|n| *n == e.name))
            });
            let picked = exact.or_else(|| {
                env.snapshot
                    .entries
                    .iter()
                    .find(|e| self.spec.names.iter().any(|n| *n == e.name))
            });
            if let Some(e) = picked {
                self.owned = Some(Owned { pid: e.pid, created: e.start_time_sec });
                self.launched_pid = Some(e.pid);
                self.pending_identify = false;
                self.identify_since = None;
                found = true;
                env.log.write(
                    self.spec.id,
                    &format!("已接管 pid={} created={:?}", e.pid, e.start_time_sec),
                );
            }
            // 识别超时：目标拉起后没等到就消失，视为启动失败，按 relaunch 间隔重开
            if !found && self.pending_identify {
                let expired = self
                    .identify_since
                    .map(|t| env.now >= t + Duration::from_secs(IDENTIFY_TIMEOUT_SEC))
                    .unwrap_or(false);
                if expired {
                    env.log.write(
                        self.spec.id,
                        &format!("启动后 {}s 内未识别到目标进程，视为失败", IDENTIFY_TIMEOUT_SEC),
                    );
                    self.pending_identify = false;
                    self.identify_since = None;
                    self.last_launch_fail = Some(env.now);
                    if self.conf.relaunch_sec > 0 {
                        self.relaunch_at = Some(env.now + Duration::from_secs(self.conf.relaunch_sec));
                    }
                }
            }
        }
        // 2) 会话中：所有权丢失 -> 计划重开（开局那一轮 pending_identify 不判中途退出）
        if env.session_active && !self.pending_identify && self.owned.is_some() {
            let still_owned = self.find_owned(env.snapshot).is_some();
            let o = self.owned.take().unwrap();
            if still_owned {
                self.owned = Some(o);
            } else {
                env.log.write(self.spec.id, &format!("{}中途退出，pid={}", self.pname(), o.pid));
                if self.conf.relaunch_sec > 0 {
                    self.relaunch_at = Some(env.now + Duration::from_secs(self.conf.relaunch_sec));
                }
            }
        }
        // 3) 到点重开（被 60s 失败冷却挡住时顺延，不丢重试）
        if let Some(t) = self.relaunch_at {
            if env.now >= t {
                let cooling = self
                    .last_launch_fail
                    .map(|f| env.now < f + Duration::from_secs(60))
                    .unwrap_or(false);
                if cooling {
                    self.relaunch_at = Some(env.now + Duration::from_secs(10));
                } else {
                    self.relaunch_at = None;
                    self.try_launch(env);
                }
            }
        }
        // 4) 关闭等待/强杀阶段：回游戏必须同步取消 close_wait_until 与 WmCloseSent
        if (self.close_wait_until.is_some() || !matches!(self.close_stage, CloseStage::None))
            && env.session_active
        {
            self.close_wait_until = None;
            self.close_stage = CloseStage::None;
            env.log.write(self.spec.id, "会话恢复，取消关闭");
            return;
        }
        // 5) 到点：发 WM_CLOSE（owned + 本局新家族，单次 EnumWindows），转 Force 阶段
        if let Some(t) = self.close_wait_until {
            if env.now >= t {
                let family = self.family_pids_new(env.snapshot);
                let mut pids: Vec<u32> = Vec::with_capacity(1 + family.len());
                if let Some(o) = &self.owned {
                    pids.push(o.pid);
                }
                for (pid, _) in &family {
                    pids.push(*pid);
                }
                let fc = self.host.proc_close_windows_of_pids(&pids);
                env.log.write(
                    self.spec.id,
                    &format!("WM_CLOSE x{}（family {} 个）", fc, family.len()),
                );
                self.close_stage = CloseStage::WmCloseSent { at: env.now, family };
                self.close_wait_until = None;
            }
        }
        // 6) Force 阶段：发出 WM_CLOSE 并等 close_wait_sec（>=1s）后还活着且创建时刻匹配才强杀
        if let CloseStage::WmCloseSent { at, family } = &self.close_stage {
            let force_wait = Duration::from_secs(self.conf.close_wait_sec.max(1));
            if env.now >= *at + force_wait {
                let mut killed = 0usize;
                if self.conf.force_close {
                    if let Some(o) = &self.owned {
                        if self.pid_matches_created(o.pid, o.created) && self.host.proc_terminate(o.pid) {
                            killed += 1;
                        }
                    }
                    for (pid, created) in family {
                        if self.pid_matches_created(*pid, *created) && self.host.proc_terminate(*pid) {
                            killed += 1;
                        }
                    }
                }
                env.log.write(self.spec.id, &format!("关闭完成: 强制终止 x{}", killed));
                self.close_stage = CloseStage::None;
                self.reset_session_state();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wbox_core::procs::{ProcEntry, ProcSnapshot};
    use wbox_core::host_api::HostApi;

    struct MockHost {
        closed: std::sync::Mutex<Vec<Vec<u32>>>,
    }

    impl HostApi for MockHost {
        fn proc_close_windows_of_pids(&self, pids: &[u32]) -> usize {
            self.closed.lock().unwrap().push(pids.to_vec());
            pids.len()
        }
    }

    fn ab(pid: u32, created: u64) -> ProcEntry {
        ProcEntry {
            pid,
            name: "msiafterburner.exe".into(),
            exe: None,
            start_time_sec: Some(created),
        }
    }

    #[test]
    fn on_exit_clears_owned_and_close_stage() {
        let mut lk = Linkage::new(LinkageSpec {
            id: "afterburner",
            version: "1.1.3",
            names: &["msiafterburner.exe"],
            manage_family: true,
        });
        let mock = Arc::new(MockHost {
            closed: std::sync::Mutex::new(Vec::new()),
        });
        lk.bind_host(mock.clone());
        let mut cfg = Config::default();
        cfg.afterburner.enabled = true;
        lk.on_config(&cfg);
        lk.owned = Some(Owned { pid: 999_991, created: Some(1700000000) });
        lk.close_stage = CloseStage::WmCloseSent {
            at: Instant::now(),
            family: vec![],
        };
        let logs = std::sync::Mutex::new(Vec::new());
        lk.on_exit("guard_stop", &|s| logs.lock().unwrap().push(s.to_string()));
        assert!(lk.owned.is_none());
        assert!(matches!(lk.close_stage, CloseStage::None));
        assert!(!logs.lock().unwrap().is_empty());
        assert_eq!(
            *mock.closed.lock().unwrap(),
            vec![vec![999_991]],
            "退出收尾必须经 HostApi 回调发送 WM_CLOSE"
        );
    }

    #[test]
    fn default_conf_is_sane() {
        let lk = Linkage::new(LinkageSpec {
            id: "afterburner",
            version: "1.1.3",
            names: &["msiafterburner.exe"],
            manage_family: true,
        });
        // 默认配置未注入时 enabled=false（on_config 前不动作）
        assert!(!lk.enabled());
    }

    #[test]
    fn proc_entries_help() {
        let s = ProcSnapshot { entries: vec![ab(100, 1700000000)] };
        assert_eq!(s.count_by_name("msiafterburner.exe"), 1);
    }

    /// R10/P-B5 回归测试：热禁用联动插件时必须清理挂起中的识别/重开/关闭定时器。
    #[test]
    fn hot_disable_clears_pending_timers() {
        let mut lk = Linkage::new(LinkageSpec {
            id: "afterburner",
            version: "1.1.3",
            names: &["msiafterburner.exe"],
            manage_family: true,
        });
        let now = Instant::now();
        lk.pending_identify = true;
        lk.identify_since = Some(now);
        lk.relaunch_at = Some(now + Duration::from_secs(10));
        lk.close_wait_until = Some(now + Duration::from_secs(5));
        let mut cfg = Config::default();
        cfg.afterburner.enabled = false;
        lk.on_config(&cfg);
        assert!(!lk.enabled());
        assert!(!lk.pending_identify);
        assert!(lk.identify_since.is_none());
        assert!(lk.relaunch_at.is_none());
        assert!(lk.close_wait_until.is_none());
    }

    #[test]
    fn resume_cancels_wm_close_sent_and_end_clears_relaunch() {
        let mut lk = Linkage::new(LinkageSpec {
            id: "afterburner",
            version: "1.1.3",
            names: &["msiafterburner.exe"],
            manage_family: true,
        });
        let mut cfg = Config::default();
        cfg.afterburner.enabled = true;
        lk.on_config(&cfg);

        let now = Instant::now();
        let dir = std::env::temp_dir().join(format!("wbox-lk-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let snap = ProcSnapshot { entries: vec![] };
        let log = wbox_core::events::EventLog::new(&dir);
        let mut env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: false,
            now,
        };

        lk.owned = Some(Owned { pid: 999999, created: Some(1700000000) });
        lk.relaunch_at = Some(now + Duration::from_secs(10));
        lk.on_session(SessionEvent::End, &mut env);
        assert!(lk.relaunch_at.is_none(), "会话结束必须清除挂起的重开定时器");
        assert!(lk.close_wait_until.is_some());

        lk.close_stage = CloseStage::WmCloseSent {
            at: now,
            family: vec![(888888, Some(1700000001))],
        };
        env.session_active = true;
        lk.on_tick(&mut env);
        assert!(matches!(lk.close_stage, CloseStage::None), "会话恢复必须取消已进入的 WmCloseSent");
        assert!(lk.close_wait_until.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
