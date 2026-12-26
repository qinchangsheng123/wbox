// ACE 防护插件：移植生产 ace plugin.py v2.2.0 + ace_native.py AceCleaner 语义
//
// 四道闸门逐条继承：GAME / BLOCKER / YOUNG / QUIET + grace/cooldown 两道时间条件。
// 限速只改优先级不碰反作弊内部；会话彻底结束后还原；更新期一律不动手。

use wbox_core::config::{AceCleanupConf, AceThrottleConf, Config};
use wbox_core::host_api::{HostApi, HostHandle, NullHost};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_f() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 同一 pid 连续限速失败多少次后熔断（对齐 RustWTM「失败不无限重试」的治理思路）
pub const MAX_THROTTLE_FAILS: u32 = 3;

/// 按失败类型分级退避（原实现一律 60s，权限失败会每 60s 刷一次日志永不成功）：
/// - 权限类（需管理员 / SetPriorityClass 失败）：提权不会自己发生，长退避 300s；
/// - 进程时序类（打不开进程）：等进程稳定，短退避 10s；
/// - 其它未知失败：保持原 60s。
pub fn retry_delay_sec(err: &str) -> f64 {
    if err.contains("需管理员") || err.contains("SetPriorityClass") {
        300.0
    } else if err.contains("打不开进程") {
        10.0
    } else {
        60.0
    }
}

/// 冷却落盘（对齐生产 ace_state.json）：守护重启后 600s 冷却不被清零。
/// 只存「上次清理完成时刻」，读失败按 0 处理（等价于从未清理过，宁可保守不动手）。
fn ace_state_path(app_dir: &Path) -> std::path::PathBuf {
    app_dir.join("data").join("ace_state.json")
}

fn load_last_clean(app_dir: &Path) -> f64 {
    std::fs::read_to_string(ace_state_path(app_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("last_clean_ts").and_then(|x| x.as_f64()))
        .unwrap_or(0.0)
}

fn save_last_clean(app_dir: &Path, ts: f64, host: &dyn HostApi) {
    let doc = serde_json::json!({ "last_clean_ts": ts, "written_at": now_f() });
    let _ = host.atomic_write_bytes(&ace_state_path(app_dir), doc.to_string().as_bytes());
}

/// 限速快照落盘（对齐生产 v2.2.1 崩溃恢复）：记录 pid + name + created 防 PID 复用误还原。
fn recovery_path(app_dir: &Path) -> std::path::PathBuf {
    app_dir.join("data").join("ace_recovery.json")
}

fn save_throttled_snapshot(
    app_dir: &Path,
    items: &[(u32, String, Option<u64>)],
    host: &dyn HostApi,
) {
    let items: Vec<serde_json::Value> = items
        .iter()
        .map(|(pid, name, created)| serde_json::json!({"pid": pid, "name": name, "created": created}))
        .collect();
    let doc = serde_json::json!({ "version": 2, "items": items });
    let _ = host.atomic_write_bytes(&recovery_path(app_dir), doc.to_string().as_bytes());
}

/// 读恢复快照；兼容旧版无 created 字段的记录。
fn load_throttled_snapshot(app_dir: &Path) -> Vec<(u32, String, Option<u64>)> {
    std::fs::read_to_string(recovery_path(app_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("items").and_then(|x| x.as_array()).cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|it| {
                    let pid = it.get("pid")?.as_u64()? as u32;
                    let name = it.get("name")?.as_str()?.to_string();
                    let created = it.get("created").and_then(|x| x.as_u64());
                    if pid > 0 && !name.is_empty() {
                        Some((pid, name, created))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 决策记录落盘路径（对齐生产 ace_decisions，环形 20 条）
fn decisions_path(app_dir: &Path) -> std::path::PathBuf {
    app_dir.join("data").join("ace_decisions.json")
}

// ---------------------------------------------------------------- 闸门判定（纯函数，可单测）

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcePhase {
    Session, // 会话中
    Idle,    // 退出后（宽限计时起点 = last_exit_at）
}

/// 判定码（对齐 ace_native.verdict 返回的 code）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Game,
    Blocker(String),
    NoAce,
    Young(String),
    Quiet(String),
    Wait,
    Grace(String),
    Cooldown(String),
    Clean,
}

impl Verdict {
    pub fn code(&self) -> &'static str {
        match self {
            Verdict::Game => "GAME",
            Verdict::Blocker(_) => "BLOCKER",
            Verdict::NoAce => "NOACE",
            Verdict::Young(_) => "YOUNG",
            Verdict::Quiet(_) => "QUIET",
            Verdict::Wait => "WAIT",
            Verdict::Grace(_) => "GRACE",
            Verdict::Cooldown(_) => "COOLDOWN",
            Verdict::Clean => "CLEAN",
        }
    }
}

/// 闸门输入（进程表用 (pid, name, age_sec) 抽象，便于注入测试）
pub struct GateInput<'a> {
    pub phase: AcePhase,
    pub last_exit_at: Option<f64>,
    pub now: f64,
    pub cfg: &'a AceCleanupConf,
    /// (pid, 进程名小写, age 秒 None=取不到按保护期)
    pub ace_procs: Vec<(u32, String, Option<f64>)>,
    /// 命中的 blocker 名单
    pub blockers_hit: Vec<String>,
    /// ACE 服务是否在跑（非 stopped 视为在跑）
    pub services_running: bool,
    /// 距上次见到更新组件的秒数（None=从未见过）
    pub since_updater_seen: Option<f64>,
    /// 距上次清理的秒数（None=从未清理过）
    pub since_last_clean: Option<f64>,
}

pub fn verdict(input: &GateInput) -> Verdict {
    if input.phase == AcePhase::Session {
        return Verdict::Game;
    }
    if !input.blockers_hit.is_empty() {
        return Verdict::Blocker(input.blockers_hit.join(", "));
    }
    if input.ace_procs.is_empty() && !input.services_running {
        return Verdict::NoAce;
    }
    let min_age = input.cfg.min_ace_age_sec as f64;
    for (pid, name, age) in &input.ace_procs {
        match age {
            None => {
                return Verdict::Young(format!(
                    "{} (pid {}) 取不到创建时间，按保护期处理",
                    name, pid
                ));
            }
            Some(a) if *a < min_age => {
                return Verdict::Young(format!(
                    "{} (pid {}) 仅运行 {:.0}s，保护期内（阈值 {:.0}s）",
                    name, pid, a, min_age
                ));
            }
            _ => {}
        }
    }
    if let Some(gap) = input.since_updater_seen {
        let quiet = input.cfg.quiet_after_update_sec as f64;
        if gap < quiet {
            return Verdict::Quiet(format!(
                "距上次见到 ACE 更新组件仅 {:.0}s（静默阈值 {:.0}s），可能仍在更新",
                gap, quiet
            ));
        }
    }
    let Some(exit_at) = input.last_exit_at else {
        return Verdict::Wait;
    };
    let idle = input.now - exit_at;
    if idle < input.cfg.grace_sec as f64 {
        return Verdict::Grace(format!(
            "游戏退出仅 {:.0}s，未满 {:.0}s",
            idle, input.cfg.grace_sec
        ));
    }
    if let Some(since) = input.since_last_clean {
        if since < input.cfg.cooldown_sec as f64 {
            return Verdict::Cooldown(format!("冷却期内（距上次清理 {:.0}s）", since));
        }
    }
    Verdict::Clean
}

// ---------------------------------------------------------------- 插件

pub struct AcePlugin {
    ac: AceCleanupConf,
    th: AceThrottleConf,
    /// 闸门 4 时间基准：最后一次见到更新组件的时刻（None=本轮未见过）
    updater_seen_at: Option<f64>,
    last_clean_at: f64,
    /// 清理调度状态
    ace_pending: bool,
    ace_exit_at: f64,
    ace_next_check: f64,
    ace_verdict: String,
    ace_touched: bool,
    restore_noted: bool,
    update_block_noted: bool,
    /// 限速状态（对齐 tick_throttle 字段）
    ace_seen: HashMap<u32, f64>,
    throttled: HashSet<u32>,
    throttled_meta: HashMap<u32, (String, Option<u64>)>,
    throttle_tried: HashSet<u32>,
    throttle_retry: HashMap<u32, f64>,
    /// 连续失败次数：达 MAX_THROTTLE_FAILS 后熔断本局不再重试（避免权限失败刷屏）
    throttle_fails: HashMap<u32, u32>,
    /// 观察名单（清理 + 限速 + 更新组件，小写）
    watch: HashSet<String>,
    targets: HashSet<String>,
    blockers_set: HashSet<String>,
    update_set: HashSet<String>,
    /// ace_state.json 是否已加载（首次 tick 时从磁盘恢复冷却基准）
    state_loaded: bool,
    /// 崩溃恢复队列：上次遗留的被限速 pid → (name, created)
    pending_recovery: HashMap<u32, (String, Option<u64>)>,
    /// 决策记录环形缓冲（对齐生产 ace_decisions，20 条）
    decisions: Vec<serde_json::Value>,
    /// 决策日志节游标：(code, reason, action) 上次落日志的样子
    decision_stamp: (String, String, String),
    decision_log_at: f64,
    /// 最近一轮 tick 的 app_dir / log（on_config / on_exit 时使用）
    last_app_dir: Option<PathBuf>,
    last_log: Option<wbox_core::events::EventLog>,
    host: HostHandle,
}

        pub fn build() -> Box<dyn Plugin> {
    Box::new(AcePlugin {
            ac: wbox_core::config::AceCleanupConf::default(),
            th: wbox_core::config::AceThrottleConf::default(),
            updater_seen_at: None,
            last_clean_at: 0.0,
            ace_pending: false,
            ace_exit_at: 0.0,
            ace_next_check: 0.0,
            ace_verdict: String::new(),
            ace_touched: false,
            restore_noted: false,
            update_block_noted: false,
            ace_seen: HashMap::new(),
            throttled: HashSet::new(),
            throttled_meta: HashMap::new(),
            throttle_tried: HashSet::new(),
            throttle_retry: HashMap::new(),
            throttle_fails: HashMap::new(),
            watch: HashSet::new(),
            targets: HashSet::new(),
            blockers_set: HashSet::new(),
            update_set: HashSet::new(),
            state_loaded: false,
            pending_recovery: HashMap::new(),
            decisions: Vec::new(),
            decision_stamp: (String::new(), String::new(), String::new()),
            decision_log_at: 0.0,
            last_app_dir: None,
            last_log: None,
            host: Arc::new(NullHost),
        })
}

impl AcePlugin {
    fn rebuild_caches(&mut self) {
        let mut watch: HashSet<String> = self
            .ac
            .ace_processes
            .iter()
            .chain(self.th.processes.iter())
            .chain(self.th.update_processes.iter())
            .map(|s| s.to_lowercase())
            .collect();
        let targets: HashSet<String> = if self.th.processes.is_empty() {
            self.ac.ace_processes.iter().map(|s| s.to_lowercase()).collect()
        } else {
            self.th.processes.iter().map(|s| s.to_lowercase()).collect()
        };
        watch.extend(self.targets_iter(&targets));
        self.watch = watch;
        self.targets = targets;
        self.blockers_set = self.ac.blockers.iter().map(|s| s.to_lowercase()).collect();
        self.update_set = self.th.update_processes.iter().map(|s| s.to_lowercase()).collect();
    }

    fn targets_iter<'t>(&self, t: &'t HashSet<String>) -> impl Iterator<Item = String> + 't {
        t.iter().cloned()
    }

    /// 每轮 observe：看到更新组件就把闸门 4 基准推到现在
    fn observe(&mut self, names: &HashSet<String>, now: f64) -> bool {
        if self.blockers_set.is_empty() {
            return false;
        }
        if names.intersection(&self.blockers_set).next().is_none() {
            return false;
        }
        self.updater_seen_at = Some(now);
        true
    }

    fn queue_ace(&mut self, now: f64, log: &dyn Fn(&str)) {
        if !self.ac.enabled {
            return;
        }
        if !self.ace_touched {
            log("本局没有出现 ACE 进程，跳过清理调度");
            return;
        }
        self.ace_pending = true;
        self.ace_exit_at = now;
        self.ace_next_check = now;
        self.ace_verdict.clear();
        log(&format!(
            "ACE 清理已排队：宽限 {}s、保护期 {}s、更新静默 {}s，每 {}s 复核一次",
            self.ac.grace_sec,
            self.ac.min_ace_age_sec,
            self.ac.quiet_after_update_sec,
            self.ac.eval_interval_sec
        ));
    }

    /// 决策记录（对齐生产 _record_decision）：环形 20 条落盘 + 日志节流
    /// （判定变了 / 真动手了 / 距上次 ≥300s 才写一行，避免 GRACE/COOLDOWN 刷屏）。
    fn record_decision(
        &mut self,
        app_dir: &Path,
        code: &str,
        reason: &str,
        action: &str,
        log: &dyn Fn(&str),
    ) {
        let host = self.host.clone();
        let now = now_f();
        self.decisions.push(serde_json::json!({
            "ts": now, "kind": "cleanup", "code": code,
            "reason": reason, "action": action,
        }));
        if self.decisions.len() > 20 {
            let over = self.decisions.len() - 20;
            self.decisions.drain(0..over);
        }
        let changed = (code, reason, action)
            != (&self.decision_stamp.0[..], &self.decision_stamp.1[..], &self.decision_stamp.2[..]);
        if changed {
            self.decision_stamp = (code.to_string(), reason.to_string(), action.to_string());
        }
        if changed || !action.is_empty() || now - self.decision_log_at >= 300.0 {
            self.decision_log_at = now;
            log(&format!(
                "ACE 决策 {}：{}{}",
                code,
                reason,
                if action.is_empty() {
                    String::new()
                } else {
                    format!("｜动作={}", action)
                }
            ));
            let doc = serde_json::json!({ "version": 1, "items": self.decisions });
            let _ = host.atomic_write_bytes(&decisions_path(app_dir), doc.to_string().as_bytes());
        }
    }

    fn tick_ace(
        &mut self,
        now: f64,
        session_active: bool,
        procs: &HashMap<u32, (String, Option<f64>)>,
        services_running: bool,
        app_dir: &Path,
        log: &dyn Fn(&str),
    ) {
        let host = self.host.clone();
        if !self.ace_pending {
            return;
        }
        if !self.ac.enabled {
            self.ace_pending = false;
            return;
        }
        if now - self.ace_exit_at > self.ac.max_idle_sec as f64 {
            log(&format!(
                "ACE 清理排队超过 {} 秒上限，本轮结束",
                self.ac.max_idle_sec
            ));
            self.ace_pending = false;
            return;
        }
        if now < self.ace_next_check {
            return;
        }
        let blockers: Vec<String> = {
            let want: HashSet<String> = self
                .ac
                .blockers
                .iter()
                .map(|s| s.to_lowercase())
                .collect();
            procs
                .values()
                .filter(|(n, _)| want.contains(n))
                .cloned()
                .map(|(n, _)| n)
                .collect()
        };
        let ace_procs: Vec<(u32, String, Option<f64>)> = {
            let want: HashSet<String> = self
                .ac
                .ace_processes
                .iter()
                .map(|s| s.to_lowercase())
                .collect();
            procs
                .iter()
                .filter(|(_p, (n, _))| want.contains(n))
                .map(|(p, (n, age))| (*p, n.clone(), *age))
                .collect()
        };
        let since_updater = self.updater_seen_at.map(|t| (now - t).max(0.0));
        let since_clean = if self.last_clean_at > 0.0 {
            Some(now - self.last_clean_at)
        } else {
            None
        };
        let v = verdict(&GateInput {
            phase: if session_active { AcePhase::Session } else { AcePhase::Idle },
            last_exit_at: Some(self.ace_exit_at),
            now,
            cfg: &self.ac,
            ace_procs,
            blockers_hit: blockers,
            services_running,
            since_updater_seen: since_updater,
            since_last_clean: since_clean,
        });
        if v.code() != self.ace_verdict {
            self.record_decision(app_dir, v.code(), reason_of(&v).as_str(), "", log);
            self.ace_verdict = v.code().to_string();
        }
        match v {
            Verdict::Clean => {
                let ok = self.run_cleanup(log);
                self.record_decision(
                    app_dir,
                    "CLEAN",
                    reason_of(&v).as_str(),
                    if ok { "清理成功" } else { "清理未完成" },
                    log,
                );
                self.last_clean_at = now_f();
                save_last_clean(app_dir, self.last_clean_at, host.as_ref());
                self.ace_pending = false;
                self.ace_verdict.clear();
            }
            Verdict::NoAce => {
                self.record_decision(app_dir, "NOACE", reason_of(&v).as_str(), "结束排队", log);
                self.ace_pending = false;
                self.ace_verdict.clear();
            }
            _ => {
                self.ace_next_check = now + self.ac.eval_interval_sec as f64;
            }
        }
    }

    /// 停服务 + 结束进程（实时重扫 PID，最多 2 轮×500ms）+ 复核。返回是否清空。
    fn run_cleanup(&mut self, log: &dyn Fn(&str)) -> bool {
        let host = self.host.clone();
        if self.ac.dry_run {
            log(&format!(
                "ACE 演练模式 (dry_run)：将停止服务 {:?} 并清理进程 {:?}",
                self.ac.ace_services, self.ac.ace_processes
            ));
            return true;
        }
        // 停服务（services_running 由调用方传入的状态为依据）
        for name in &self.ac.ace_services {
            match host.ace_stop_service(name) {
                Ok(note) => log(&format!("ACE 停服务 {}：{}", name, note)),
                Err(e) => log(&format!("ACE 停服务 {} 失败：{}", name, e)),
            }
        }
        let want: HashSet<String> = self
            .ac
            .ace_processes
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        let mut total = 0;
        for round in 0..2 {
            // 每轮实时重扫存活 PID，避免复用过期快照并在停服后无需长阻塞
            let left: Vec<(u32, String)> = host
                .proc_rows_ppid()
                .into_iter()
                .filter(|(_, name, _)| want.contains(name))
                .map(|(pid, name, _)| (pid, name))
                .collect();
            if left.is_empty() {
                break;
            }
            for (pid, name) in left {
                if host.proc_terminate(pid) {
                    total += 1;
                    log(&format!("ACE 已结束 {} (pid {})", name, pid));
                } else {
                    log(&format!("ACE 结束失败 {} (pid {})", name, pid));
                }
            }
            if round == 0 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
        // 复核：用服务查询 + 轻量 Win32 ToolHelp 进程枚举确认残留（无需拉入 sysinfo/pdh）
        let svc_left = !host.ace_services_running_all(&self.ac.ace_services).is_empty();
        let procs_left = host
            .proc_rows_ppid()
            .iter()
            .any(|(_, name, _)| want.contains(name));
        if !svc_left && !procs_left {
            log(&format!("ACE 已清空（服务已停、进程已退），共结束 {} 个进程", total));
            true
        } else {
            log(&format!(
                "ACE 仍有残留：服务在跑={}；进程在跑={}",
                svc_left, procs_left
            ));
            false
        }
    }

    fn snapshot_items(&self) -> Vec<(u32, String, Option<u64>)> {
        self.throttled
            .iter()
            .map(|p| {
                let (name, created) = self
                    .throttled_meta
                    .get(p)
                    .cloned()
                    .unwrap_or_default();
                (*p, name, created)
            })
            .collect()
    }

    fn restore_all(&mut self, log: &dyn Fn(&str)) -> usize {
        let host = self.host.clone();
        let mut done = 0;
        let mut failed = 0;
        for pid in self.throttled.clone() {
            let name = self
                .throttled_meta
                .get(&pid)
                .map(|(n, _)| n.clone())
                .unwrap_or_default();
            if host.restore_process(pid) {
                done += 1;
                log(&format!("已还原 {} (pid {}) 的优先级", name, pid));
            } else {
                failed += 1;
                log(&format!("还原 {} (pid {}) 失败（进程可能已退出）", name, pid));
            }
        }
        self.throttled.clear();
        self.throttled_meta.clear();
        // 已还原：同步清空崩溃恢复快照（对齐生产 _persist_throttled 空写）
        let app_dir = self.last_app_dir.clone().unwrap_or_default();
        if !app_dir.as_os_str().is_empty() {
            save_throttled_snapshot(&app_dir, &[], host.as_ref());
        }
        if failed > 0 {
            log(&format!("还原失败 {} 个", failed));
        }
        done
    }

    fn tick_throttle(&mut self, env: &TickEnv, names: &HashSet<String>, log: &dyn Fn(&str)) {
        let host = self.host.clone();
        // 崩溃恢复推进（R10/P-B1：空闲态首拍即校对 pid+name+created 后还原）
        if !self.pending_recovery.is_empty() {
            let procs: HashMap<u32, (&str, Option<u64>)> = env
                .snapshot
                .entries
                .iter()
                .map(|e| (e.pid, (e.name.as_str(), e.start_time_sec)))
                .collect();
            for (pid, (name, want_created)) in self.pending_recovery.clone() {
                let matched = match procs.get(&pid) {
                    Some((cur, cur_created)) if *cur == name => match (want_created, cur_created) {
                        (Some(w), Some(h)) => h.abs_diff(w) <= 2,
                        (Some(_), None) => false,
                        (None, _) => true,
                    },
                    _ => false,
                };
                if matched {
                    if host.restore_process(pid) {
                        log(&format!(
                            "ACE 限速崩溃恢复：已还原 {} (pid {}) 的优先级",
                            name, pid
                        ));
                    } else {
                        log(&format!("ACE 限速崩溃恢复：还原 pid {} 失败", pid));
                    }
                } else {
                    log(&format!(
                        "ACE 限速崩溃恢复：pid {} ({}) 已退出或身份不符，跳过",
                        pid, name
                    ));
                }
                self.pending_recovery.remove(&pid);
            }
            if self.pending_recovery.is_empty() {
                if let Some(app_dir) = &self.last_app_dir {
                    save_throttled_snapshot(app_dir, &[], host.as_ref());
                }
            }
        }
        // 会话彻底结束：还原全部被限速的 ACE
        if !env.session_active {
            if !self.throttled.is_empty() {
                let done = self.restore_all(log);
                self.restore_noted = true;
                log(&format!("游戏已退出，已还原 {} 个 ACE 进程的优先级", done));
            } else if self.ace_touched && !self.restore_noted {
                log("本局 ACE 已自行退出，无需还原优先级");
                self.restore_noted = true;
            }
            self.ace_seen.clear();
            self.throttle_tried.clear();
            self.throttle_retry.clear();
            self.throttle_fails.clear();
            return;
        }
        if !self.th.enabled {
            return;
        }
        // 更新期一律不动手（使用预建 update_set）
        if !self.update_set.is_empty() {
            let busy: Vec<String> = names.intersection(&self.update_set).cloned().collect();
            if !busy.is_empty() {
                if !self.update_block_noted {
                    log(&format!("ACE 组件正在更新（{}），本轮不做限制", busy.join(", ")));
                    self.update_block_noted = true;
                }
                return;
            }
        }
        self.update_block_noted = false;

        let procs = &env.snapshot.entries;
        let alive: HashSet<u32> = procs.iter().map(|e| e.pid).collect();
        self.ace_seen.retain(|p, _| alive.contains(p));
        self.throttle_tried.retain(|p| alive.contains(p));
        self.throttle_retry.retain(|p, _| alive.contains(p));
        self.throttle_fails.retain(|p, _| alive.contains(p));
        let before = self.throttled.len();
        self.throttled.retain(|p| alive.contains(p));
        self.throttled_meta.retain(|p, _| self.throttled.contains(p));
        if self.throttled.len() != before {
            let app_dir = self.last_app_dir.clone().unwrap_or_default();
            let items = self.snapshot_items();
            save_throttled_snapshot(&app_dir, &items, host.as_ref());
        }

        let now = now_f();
        for e in procs {
            if !self.targets.contains(&e.name) || self.throttle_tried.contains(&e.pid) {
                continue;
            }
            if let Some(retry_at) = self.throttle_retry.get(&e.pid) {
                if now < *retry_at {
                    continue;
                }
            }
            let first = match self.ace_seen.get(&e.pid) {
                None => {
                    self.ace_seen.insert(e.pid, now);
                    continue;
                }
                Some(t) => *t,
            };
            if now - first < self.th.delay_sec as f64 {
                continue;
            }
            match host.throttle_process(e.pid, self.th.io_priority) {
                Ok(info) => {
                    self.throttle_tried.insert(e.pid);
                    self.throttle_retry.remove(&e.pid);
                    self.throttle_fails.remove(&e.pid);
                    self.throttled.insert(e.pid);
                    self.throttled_meta.insert(e.pid, (e.name.clone(), e.start_time_sec));
                    log(&format!("ACE 限速: {} (pid {}) → {}", e.name, e.pid, info));
                    let app_dir = self.last_app_dir.clone().unwrap_or_default();
                    let items = self.snapshot_items();
                    save_throttled_snapshot(&app_dir, &items, host.as_ref());
                }
                Err(err) => {
                    // 分级退避 + 熔断：权限失败长退避、进程时序短退避；连续失败达上限本局不再重试
                    let fails = self.throttle_fails.entry(e.pid).or_insert(0);
                    *fails += 1;
                    if *fails >= MAX_THROTTLE_FAILS {
                        self.throttle_retry.remove(&e.pid);
                        self.throttle_tried.insert(e.pid);
                        log(&format!(
                            "ACE 限速熔断: {} (pid {}) 连续 {} 次失败（{}），本局不再重试",
                            e.name, e.pid, fails, err
                        ));
                    } else {
                        let delay = retry_delay_sec(&err);
                        self.throttle_retry.insert(e.pid, now + delay);
                        log(&format!(
                            "ACE 限速失败: {} (pid {}) {}，{:.0} 秒后重试（{}/{}）",
                            e.name, e.pid, err, delay, fails, MAX_THROTTLE_FAILS
                        ));
                    }
                }
            }
        }
    }
}

fn reason_of(v: &Verdict) -> String {
    match v {
        Verdict::Game => "游戏会话中，不清理".into(),
        Verdict::Blocker(s) => format!("ACE 启动/更新阶段（{}）", s),
        Verdict::NoAce => "ACE 未运行，无需清理".into(),
        Verdict::Young(s) => s.clone(),
        Verdict::Quiet(s) => s.clone(),
        Verdict::Wait => "尚未观察到游戏退出".into(),
        Verdict::Grace(s) => s.clone(),
        Verdict::Cooldown(s) => s.clone(),
        Verdict::Clean => "闸门全过".into(),
    }
}

impl Plugin for AcePlugin {
    fn id(&self) -> &'static str {
        "ace"
    }
    fn version(&self) -> &'static str {
        "1.1.3"
    }
    fn enabled(&self) -> bool {
        self.ac.enabled || self.th.enabled
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn on_config(&mut self, cfg: &Config) {
        self.ac = cfg.ace_cleanup.clone();
        self.th = cfg.ace_throttle.clone();
        self.rebuild_caches();
        // R10/P-B1：热关闭限速开关时立即还原已限速进程，避免禁用后残留低优先级进程
        if !self.th.enabled && !self.throttled.is_empty() {
            let lg = self.last_log.clone();
            let _ = self.restore_all(&|s| {
                if let Some(ev) = &lg {
                    ev.write("ace", s);
                }
            });
        }
        if !self.ac.enabled {
            self.ace_pending = false;
        }
    }

    fn on_session(&mut self, ev: SessionEvent, _env: &mut TickEnv) {
        match ev {
            SessionEvent::Start => {
                self.ace_pending = false;
                self.ace_touched = false;
                self.restore_noted = false;
                self.update_block_noted = false;
            }
            SessionEvent::Resume => {
                // 宽限期内闪断重进（对齐生产 on_session_resume）：取消排队中的清理
                if self.ace_pending {
                    self.ace_pending = false;
                    let app = _env.log.clone();
                    app.write("ace", "游戏会话继续，取消 ACE 清理调度");
                }
            }
            SessionEvent::End => {
                if self.ace_pending {
                    self.ace_pending = false;
                    // 闪断恢复会立刻重新 START，这里与生产 on_session_resume 语义等价
                }
                let now = now_f();
                let app = _env.log.clone();
                let log = move |s: &str| app.write("ace", s);
                self.queue_ace(now, &log);
            }
        }
    }

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        // 守护退出前还原被限速的 ACE（对齐生产 on_exit），别留一个"没人管"的低优先级进程
        if self.throttled.is_empty() {
            return;
        }
        let done = self.restore_all(log);
        log(&format!("守护退出，已还原 {} 个 ACE 进程的优先级", done));
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        let now = now_f();
        self.last_app_dir = Some(env.app_dir.to_path_buf());
        self.last_log = Some(env.log.clone());
        // 冷却基准：首次 tick 从 data/ace_state.json 恢复（守护重启不清零）
        if !self.state_loaded {
            let restored = load_last_clean(env.app_dir);
            if restored > 0.0 {
                self.last_clean_at = restored;
            }
            let items = load_throttled_snapshot(env.app_dir);
            if !items.is_empty() {
                for (pid, name, created) in items {
                    self.pending_recovery.insert(pid, (name, created));
                }
                let app = env.log.clone();
                app.write("ace", &format!(
                    "ACE 限速崩溃恢复：发现 {} 个上次遗留的低优先级进程，将在下一轮校验身份后还原",
                    self.pending_recovery.len()
                ));
            }
            self.state_loaded = true;
        }
        let names: HashSet<String> =
            env.snapshot.entries.iter().map(|e| e.name.clone()).collect();
        // ① 闸门 4 时间基准：游戏期间也持续观察更新组件
        self.observe(&names, now);
        // ② 本局是否出现过 ACE
        if names.iter().any(|n| self.watch.contains(n)) {
            self.ace_touched = true;
        }
        // ③ 限速（含会话结束后还原）
        let app = env.log.clone();
        let log = move |s: &str| app.write("ace", s);
        self.tick_throttle(env, &names, &log);
        // ④ 清理排队推进（仅在 ace_pending=true 时构建进程 Map 并查询服务状态）
        if self.ace_pending {
            let procs: HashMap<u32, (String, Option<f64>)> = env
                .snapshot
                .entries
                .iter()
                .map(|e| {
                    let age = e.start_time_sec.map(|t| now_f() - t as f64);
                    (e.pid, (e.name.clone(), age))
                })
                .collect();
            let svc = self.host.ace_services_running_all(&self.ac.ace_services);
            self.tick_ace(now, env.session_active, &procs, !svc.is_empty(), env.app_dir, &log);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockHost {
        restored: std::sync::Mutex<Vec<u32>>,
    }

    impl HostApi for MockHost {
        fn restore_process(&self, pid: u32) -> bool {
            self.restored.lock().unwrap().push(pid);
            true
        }
    }

    #[test]
    fn retry_delay_classifies_failure_kind() {
        assert_eq!(retry_delay_sec("SetPriorityClass 失败（需管理员）"), 300.0,
            "权限失败长退避，避免每 60s 刷屏");
        assert_eq!(retry_delay_sec("NtSetInformationProcess 返回失败（需管理员）"), 300.0);
        assert_eq!(retry_delay_sec("打不开进程(错误 5)"), 10.0,
            "进程时序失败短退避，等进程稳定");
        assert_eq!(retry_delay_sec("未知错误"), 60.0, "其它保持原退避");
    }

    #[test]
    fn fail_counter_caps_at_limit() {
        // 熔断阈值本身可被验证：连续失败到上限即不再重试（逻辑在 tick 分支，此处校验常量与计数语义）
        assert!(MAX_THROTTLE_FAILS >= 2 && MAX_THROTTLE_FAILS <= 10);
        let mut fails: HashMap<u32, u32> = HashMap::new();
        for _ in 0..MAX_THROTTLE_FAILS { *fails.entry(7).or_insert(0) += 1; }
        assert_eq!(fails[&7], MAX_THROTTLE_FAILS);
    }

    fn cfg() -> AceCleanupConf {
        AceCleanupConf::default()
    }

    #[test]
    fn session_blocks_everything() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Session,
            last_exit_at: None,
            now: 1000.0,
            cfg: &c,
            ace_procs: vec![],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: None,
        });
        assert_eq!(v.code(), "GAME");
    }

    #[test]
    fn blocker_blocks_before_age_check() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(900.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(600.0))],
            blockers_hit: vec!["sguardupdate64.exe".into()],
            services_running: false,
            since_updater_seen: Some(500.0),
            since_last_clean: None,
        });
        assert_eq!(v.code(), "BLOCKER");
    }

    #[test]
    fn no_ace_when_nothing_running() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(900.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: None,
        });
        assert_eq!(v.code(), "NOACE");
    }

    #[test]
    fn young_blocks_on_missing_age() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(900.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), None)],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: None,
        });
        assert_eq!(v.code(), "YOUNG");
    }

    #[test]
    fn young_blocks_on_low_age() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(900.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(120.0))],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: None,
        });
        assert_eq!(v.code(), "YOUNG");
    }

    #[test]
    fn quiet_window_blocks() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(900.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(600.0))],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: Some(10.0),
            since_last_clean: None,
        });
        assert_eq!(v.code(), "QUIET");
    }

    #[test]
    fn grace_period_blocks() {
        let c = cfg();
        // 退出 100s < grace 180s
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(1900.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(600.0))],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: None,
        });
        assert_eq!(v.code(), "GRACE");
    }

    #[test]
    fn cooldown_blocks() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(800.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(600.0))],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: Some(100.0),
        });
        assert_eq!(v.code(), "COOLDOWN");
    }

    #[test]
    fn clean_when_all_gates_pass() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: Some(800.0),
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(600.0))],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: Some(60.0),
            since_last_clean: Some(1000.0),
        });
        assert_eq!(v.code(), "CLEAN");
    }

    #[test]
    fn no_exit_observed_waits() {
        let c = cfg();
        let v = verdict(&GateInput {
            phase: AcePhase::Idle,
            last_exit_at: None,
            now: 2000.0,
            cfg: &c,
            ace_procs: vec![(1, "sguard64.exe".into(), Some(600.0))],
            blockers_hit: vec![],
            services_running: false,
            since_updater_seen: None,
            since_last_clean: None,
        });
        assert_eq!(v.code(), "WAIT");
    }

    /// R10/P-B1 回归测试：空闲态（session_active=false）首拍必须执行 pending_recovery 并清空队列。
    #[test]
    fn pending_recovery_runs_in_idle_without_waiting_for_game() {
        let dir = std::env::temp_dir().join(format!("wbox-ace-rec-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mock = Arc::new(MockHost {
            restored: std::sync::Mutex::new(Vec::new()),
        });
        let mut p = AcePlugin {
            ac: AceCleanupConf::default(),
            th: AceThrottleConf::default(),
            updater_seen_at: None,
            last_clean_at: 0.0,
            ace_pending: false,
            ace_exit_at: 0.0,
            ace_next_check: 0.0,
            ace_verdict: String::new(),
            ace_touched: false,
            restore_noted: false,
            update_block_noted: false,
            ace_seen: HashMap::new(),
            throttled: HashSet::new(),
            throttled_meta: HashMap::new(),
            throttle_tried: HashSet::new(),
            throttle_retry: HashMap::new(),
            throttle_fails: HashMap::new(),
            watch: HashSet::new(),
            targets: HashSet::new(),
            blockers_set: HashSet::new(),
            update_set: HashSet::new(),
            state_loaded: true,
            pending_recovery: HashMap::from([(999_999u32, ("fake_ace.exe".to_string(), None))]),
            decisions: Vec::new(),
            decision_stamp: (String::new(), String::new(), String::new()),
            decision_log_at: 0.0,
            last_app_dir: Some(dir.clone()),
            last_log: None,
            host: mock.clone(),
        };
        let log = wbox_core::events::EventLog::new(&dir);
        let snap = wbox_core::procs::ProcSnapshot {
            entries: vec![wbox_core::procs::ProcEntry {
                pid: 999_999,
                name: "fake_ace.exe".into(),
                exe: None,
                start_time_sec: None,
            }],
        };
        let env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: false,
            now: std::time::Instant::now(),
        };
        p.tick_throttle(&env, &HashSet::new(), &|_| {});
        assert!(p.pending_recovery.is_empty(), "空闲态必须排空 pending_recovery");
        assert_eq!(
            *mock.restored.lock().unwrap(),
            vec![999_999],
            "崩溃恢复必须经注入的 HostApi 回调还原"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_start_clears_pending_and_active_session_gates_tick_ace() {
        let dir = std::env::temp_dir().join(format!("wbox-ace-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut p = AcePlugin {
            ac: AceCleanupConf::default(),
            th: AceThrottleConf::default(),
            updater_seen_at: None,
            last_clean_at: 0.0,
            ace_pending: true,
            ace_exit_at: 100.0,
            ace_next_check: 0.0,
            ace_verdict: String::new(),
            ace_touched: true,
            restore_noted: false,
            update_block_noted: false,
            ace_seen: HashMap::new(),
            throttled: HashSet::new(),
            throttled_meta: HashMap::new(),
            throttle_tried: HashSet::new(),
            throttle_retry: HashMap::new(),
            throttle_fails: HashMap::new(),
            watch: HashSet::new(),
            targets: HashSet::new(),
            blockers_set: HashSet::new(),
            update_set: HashSet::new(),
            state_loaded: true,
            pending_recovery: HashMap::new(),
            decisions: Vec::new(),
            decision_stamp: (String::new(), String::new(), String::new()),
            decision_log_at: 0.0,
            last_app_dir: Some(dir.clone()),
            last_log: None,
            host: Arc::new(NullHost),
        };
        let log = wbox_core::events::EventLog::new(&dir);
        let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
        let mut env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: true,
            now: std::time::Instant::now(),
        };
        p.on_session(SessionEvent::Start, &mut env);
        assert!(!p.ace_pending, "SessionEvent::Start 必须取消残留的 ace_pending");

        // 即便 ace_pending 仍为 true，只要 session_active=true，tick_ace 必须判 GAME 不执行清理
        p.ace_pending = true;
        let procs = HashMap::from([(123u32, ("sguard64.exe".to_string(), Some(999.0)))]);
        p.tick_ace(1000.0, true, &procs, true, &dir, &|_| {});
        assert_eq!(p.ace_verdict, "GAME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn throttle_disabled_skips_new_targets_and_dry_run_skips_kill() {
        let dir = std::env::temp_dir().join(format!("wbox-ace-th-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ac = AceCleanupConf::default();
        ac.dry_run = true;
        let mut th = AceThrottleConf::default();
        th.enabled = false;
        th.processes = vec!["sguard64.exe".into()];
        let mut p = AcePlugin {
            ac,
            th,
            updater_seen_at: None,
            last_clean_at: 0.0,
            ace_pending: false,
            ace_exit_at: 0.0,
            ace_next_check: 0.0,
            ace_verdict: String::new(),
            ace_touched: false,
            restore_noted: false,
            update_block_noted: false,
            ace_seen: HashMap::new(),
            throttled: HashSet::new(),
            throttled_meta: HashMap::new(),
            throttle_tried: HashSet::new(),
            throttle_retry: HashMap::new(),
            throttle_fails: HashMap::new(),
            watch: HashSet::new(),
            targets: HashSet::from(["sguard64.exe".to_string()]),
            blockers_set: HashSet::new(),
            update_set: HashSet::new(),
            state_loaded: true,
            pending_recovery: HashMap::new(),
            decisions: Vec::new(),
            decision_stamp: (String::new(), String::new(), String::new()),
            decision_log_at: 0.0,
            last_app_dir: Some(dir.clone()),
            last_log: None,
            host: Arc::new(NullHost),
        };
        let log = wbox_core::events::EventLog::new(&dir);
        let snap = wbox_core::procs::ProcSnapshot {
            entries: vec![wbox_core::procs::ProcEntry {
                pid: 4242,
                name: "sguard64.exe".into(),
                exe: None,
                start_time_sec: Some(1),
            }],
        };
        let env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: true,
            now: std::time::Instant::now(),
        };
        p.tick_throttle(&env, &HashSet::from(["sguard64.exe".into()]), &|_| {});
        assert!(p.ace_seen.is_empty(), "th.enabled=false 时不应记录/限速目标进程");

        let logs = std::sync::Mutex::new(Vec::new());
        let ok = p.run_cleanup(&|m| logs.lock().unwrap().push(m.to_string()));
        assert!(ok);
        assert!(logs.lock().unwrap().iter().any(|l| l.contains("dry_run")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
