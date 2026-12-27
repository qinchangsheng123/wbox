// 插件框架：Plugin trait + 会话事件 + 分发治理（zip 化后插件本体在各 plugin-* cdylib）
// 语义对齐 WBOX plugin_api.py API_VERSION=1：on_session_* / on_tick / on_config
//
// v0.7.10 补齐生产 plugin_host.py 的**分发治理**（此前只有裸 for 循环，注释却写着「互相隔离」）：
//   - 所有钩子过 catch_unwind：插件 panic 只记错误，不带走管理员权限的守护进程
//     （生产对应 try/except BaseException，见 plugin_host.py:612/1141）
//   - error_count / last_error / last_error_at / ticks / slow_* 落盘 plugins_state.json
//   - on_tick 连续失败 TICK_FAIL_DEGRADE 次 → 降频为每 TICK_SKIP_ROUNDS 轮一次，成功一次立即恢复
//   - 钩子耗时 ≥ HOOK_SLOW_SEC 记 slow_*；连续 HOOK_SLOW_DEGRADE 次超线标记 degraded（只记录不卸载）


use crate::config::Config;
use crate::events::EventLog;
use crate::procs::{ProcEntry, ProcSnapshot};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 钩子告警线（生产 HOOK_SLOW_SEC = 5.0）
pub const HOOK_SLOW_SEC: f64 = 5.0;
/// 连续超线多少次判定 degraded（生产 HOOK_SLOW_DEGRADE）
pub const HOOK_SLOW_DEGRADE: u32 = 3;
/// on_tick 连续失败多少次开始降频（生产 TICK_FAIL_DEGRADE）
pub const TICK_FAIL_DEGRADE: u32 = 3;
/// 降频后每多少轮才跑一次（生产 TICK_SKIP_ROUNDS）
pub const TICK_SKIP_ROUNDS: u64 = 3;
/// 单次插件钩子的看门狗超时：超时后主循环/退出流程立即返回，插件健康降级并跳过后续调度。
/// 不 TerminateThread、不卸载插件 DLL（避免 0xC0000005）；超时工作线程留待进程退出回收。
pub const HOOK_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(2);
/// 退出阶段所有插件 on_exit 共享的总预算：卡死插件不能把守护退出拖死。
pub const ON_EXIT_TOTAL_BUDGET: Duration = Duration::from_secs(4);

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 会话迁移事件（对齐 WBOX on_session_start / on_session_end）
/// Start = idle→active（新开局）；Resume = 宽限期内闪断重进（沿用会话，
/// 对齐生产 on_session_resume：不重置基线、不重启）；End = active→grace。
/// Grace 到期后不重复发。
#[derive(Clone, Copy, Debug)]
pub enum SessionEvent {
    Start,
    Resume,
    End,
}

/// 每 tick 传给插件的环境
pub struct TickEnv<'a> {
    pub snapshot: &'a ProcSnapshot,
    pub log: &'a EventLog,
    pub app_dir: &'a Path,
    pub session_active: bool,
    pub now: Instant,
}

pub trait Plugin: Send {
    fn id(&self) -> &'static str;
    /// 插件自身版本（与 exe 版本解耦；内置插件在各自插件内显式实现，第三方插件默认 0.0.0，
    /// 加载器会以 manifest plugin.json 的 version 补位）
    fn version(&self) -> &'static str {
        "0.0.0"
    }
    fn enabled(&self) -> bool;
    fn on_config(&mut self, cfg: &Config);
    fn on_session(&mut self, ev: SessionEvent, env: &mut TickEnv);
    fn on_tick(&mut self, env: &mut TickEnv);
    /// 守护启动钩子（对齐生产 on_start；如弹窗的启动清理、悬浮窗建窗）
    fn on_start(&mut self, _env: &mut TickEnv) {}
    /// 守护退出钩子（对齐生产 on_exit；契约：不得阻塞超过 2 秒）
    /// reason = "guard_stop"（stop.flag / 托盘退出）
    fn on_exit(&mut self, _reason: &str, _log: &dyn Fn(&str)) {}
    /// ABI v3：由宿主加载器在 on_config/on_tick 前注入宿主能力回调句柄。
    fn bind_host(&mut self, _host: crate::host_api::HostHandle) {}
}

/// 单插件运行状态（字段对齐生产 plugins_state.json）
#[derive(Clone)]
pub struct PluginStat {
    pub id: String,
    pub version: String,
    pub enabled: bool,
    pub degraded: bool,
    pub error_count: u64,
    pub last_error: String,
    pub last_error_at: f64,
    pub ticks: u64,
    pub tick_fails: u32,
    pub tick_skipped: u64,
    pub slow_hook: &'static str,
    pub slow_sec: f64,
    pub slow_count: u64,
    pub slow_streak: u32,
}

impl PluginStat {
    fn new(id: impl Into<String>, version: impl Into<String>, enabled: bool) -> Self {
        PluginStat {
            id: id.into(),
            version: version.into(),
            enabled,
            degraded: false,
            error_count: 0,
            last_error: String::new(),
            last_error_at: 0.0,
            ticks: 0,
            tick_fails: 0,
            tick_skipped: 0,
            slow_hook: "",
            slow_sec: 0.0,
            slow_count: 0,
            slow_streak: 0,
        }
    }

    pub fn status(&self) -> &'static str {
        if self.degraded {
            "degraded"
        } else if self.error_count > 0 && self.tick_fails >= TICK_FAIL_DEGRADE {
            "error"
        } else {
            "ok"
        }
    }
}

/// 工作线程侧独立的钩子环境：TickEnv 含引用不能跨线程，故按需 owned 化后在钩子线程重建。
struct WorkerEnv {
    snapshot: Arc<ProcSnapshot>,
    log: EventLog,
    app_dir: PathBuf,
    session_active: bool,
    now: Instant,
}

fn clone_proc_snapshot(s: &ProcSnapshot) -> ProcSnapshot {
    ProcSnapshot {
        entries: s
            .entries
            .iter()
            .map(|e| ProcEntry {
                pid: e.pid,
                name: e.name.clone(),
                exe: e.exe.clone(),
                start_time_sec: e.start_time_sec,
            })
            .collect(),
    }
}

impl WorkerEnv {
    fn from_tick_env(env: &TickEnv<'_>) -> Self {
        WorkerEnv {
            snapshot: Arc::new(clone_proc_snapshot(env.snapshot)),
            log: env.log.clone(),
            app_dir: env.app_dir.to_path_buf(),
            session_active: env.session_active,
            now: env.now,
        }
    }
}

struct ConfigOutcome {
    hook: Result<(), String>,
    enabled: Result<bool, String>,
}

struct HookOutcome {
    enabled: Option<Result<bool, String>>,
    hook: Result<(), String>,
}

struct ExitOutcome {
    hook: Result<(), String>,
    logs: Vec<String>,
}

enum WorkerCmd {
    Config {
        cfg: Arc<Config>,
        reply: mpsc::Sender<ConfigOutcome>,
    },
    Session {
        ev: SessionEvent,
        env: Arc<WorkerEnv>,
        reply: mpsc::Sender<HookOutcome>,
    },
    OnStart {
        env: Arc<WorkerEnv>,
        reply: mpsc::Sender<HookOutcome>,
    },
    Tick {
        env: Arc<WorkerEnv>,
        reply: mpsc::Sender<HookOutcome>,
    },
    OnExit {
        reason: String,
        reply: mpsc::Sender<ExitOutcome>,
    },
}

/// 专用插件工作线程：独占插件实例并串行执行钩子；只通过 mpsc 与主循环交互。
/// 钩子 panic 在 worker 内 catch_unwind；超时后主循环直接放弃等待并跳过该插件，
/// 工作线程保持存活（不 TerminateThread、不 FreeLibrary），插件实例随通道关闭在退出时释放。
fn run_worker(mut plugin: Box<dyn Plugin>, rx: mpsc::Receiver<WorkerCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Config { cfg, reply } => {
                let hook = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    plugin.on_config(&cfg)
                }))
                .map_err(|e| panic_text(&e));
                let enabled = plugin_call_enabled(&*plugin);
                let _ = reply.send(ConfigOutcome { hook, enabled });
            }
            WorkerCmd::Session { ev, env, reply } => {
                let out = worker_env_hook(&mut *plugin, &env, true, |p, e| p.on_session(ev, e));
                let _ = reply.send(out);
            }
            WorkerCmd::OnStart { env, reply } => {
                let out = worker_env_hook(&mut *plugin, &env, true, |p, e| p.on_start(e));
                let _ = reply.send(out);
            }
            WorkerCmd::Tick { env, reply } => {
                let out = worker_env_hook(&mut *plugin, &env, true, |p, e| p.on_tick(e));
                let _ = reply.send(out);
            }
            WorkerCmd::OnExit { reason, reply } => {
                let logs = Mutex::new(Vec::<String>::new());
                let hook = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    plugin.on_exit(&reason, &|s: &str| {
                        logs.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(s.to_string());
                    });
                }))
                .map_err(|e| panic_text(&e));
                let logs = logs.into_inner().unwrap_or_else(|e| e.into_inner());
                let _ = reply.send(ExitOutcome { hook, logs });
            }
        }
    }
}

fn worker_env_hook<F>(
    plugin: &mut dyn Plugin,
    env: &WorkerEnv,
    check_enabled: bool,
    hook: F,
) -> HookOutcome
where
    F: FnOnce(&mut dyn Plugin, &mut TickEnv<'_>),
{
    let enabled = if check_enabled {
        Some(plugin_call_enabled(plugin))
    } else {
        None
    };
    if matches!(&enabled, Some(Ok(false)) | Some(Err(_))) {
        return HookOutcome {
            enabled,
            hook: Ok(()),
        };
    }
    let mut local = TickEnv {
        snapshot: &env.snapshot,
        log: &env.log,
        app_dir: env.app_dir.as_path(),
        session_active: env.session_active,
        now: env.now,
    };
    let hook = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(plugin, &mut local)))
        .map_err(|e| panic_text(&e));
    HookOutcome { enabled, hook }
}

struct PluginWorker {
    cmd_tx: mpsc::Sender<WorkerCmd>,
    /// 钩子超时/工作线程异常后置位：跳过该插件的全部后续调度。
    timed_out: bool,
}

/// 分发器：每个插件托管到专用工作线程，按 channel + recv_timeout 施加看门狗超时；
/// 单插件故障（panic/超时）被隔离并计入状态，不阻塞其它健康插件。
pub struct PluginHost {
    workers: Vec<PluginWorker>,
    stats: Vec<PluginStat>,
    tick_seq: u64,
    /// 治理事件（降频/degraded/超时），由 main 取走写日志
    notices: Vec<String>,
    /// 上次落盘的 plugins JSON 快照串（未变化且目标文件存在时跳过写盘）
    last_state_json: Mutex<String>,
    hook_timeout: Duration,
    exit_budget: Duration,
}

impl PluginHost {
    /// 由加载器组装（内置 build_all 已被 zip 化取代）
    pub fn with_plugins(plugins: Vec<Box<dyn Plugin>>) -> Self {
        let mut host = PluginHost {
            workers: Vec::new(),
            stats: Vec::new(),
            tick_seq: 0,
            notices: Vec::new(),
            last_state_json: Mutex::new(String::new()),
            hook_timeout: HOOK_WATCHDOG_TIMEOUT,
            exit_budget: ON_EXIT_TOTAL_BUDGET,
        };
        for p in plugins {
            if let Err(e) = host.push(p) {
                host.notices.push(format!("插件元数据读取失败（已跳过）: {}", e));
            }
        }
        host
    }

    pub fn ids(&self) -> Vec<String> {
        self.stats.iter().map(|s| s.id.clone()).collect()
    }

    /// 追加插件并按其自报 id/version/enabled 建运行状态。
    /// 第三方插件的这几个方法也可能 panic；任一失败则不加入宿主并返回 Err。
    pub fn push(&mut self, p: Box<dyn Plugin>) -> Result<(), String> {
        let id = plugin_call_id(&*p)?;
        let version = plugin_call_version(&*p)?;
        let enabled = plugin_call_enabled(&*p)?;
        let st = PluginStat::new(id, version, enabled);
        let (tx, rx) = mpsc::channel();
        let thread_name = format!("wbox-plugin-{}", id);
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || run_worker(p, rx))
            .map_err(|e| format!("启动插件 {} 工作线程失败: {}", id, e))?;
        self.stats.push(st);
        self.workers.push(PluginWorker {
            cmd_tx: tx,
            timed_out: false,
        });
        Ok(())
    }

    /// 测试/嵌入场景可注入更小的看门狗与退出预算（生产默认 2s / 4s）。
    pub fn with_timeouts(mut self, hook_timeout: Duration, exit_budget: Duration) -> Self {
        self.hook_timeout = hook_timeout;
        self.exit_budget = exit_budget;
        self
    }

    /// 实验入口裁剪：只保留指定 id 的插件（未匹配 id 返回错误）。
    pub fn retain_ids(&mut self, ids: &[String]) -> Result<(), String> {
        let available: Vec<String> = self.stats.iter().map(|s| s.id.clone()).collect();
        for id in ids {
            if !available.iter().any(|a| a == id) {
                return Err(format!("未知插件 {}，可用: {:?}", id, available));
            }
        }
        let old_workers = std::mem::take(&mut self.workers);
        let old_stats = std::mem::take(&mut self.stats);
        for (w, s) in old_workers.into_iter().zip(old_stats.into_iter()) {
            if ids.iter().any(|id| id == &s.id) {
                self.workers.push(w);
                self.stats.push(s);
            } else {
                drop(w);
            }
        }
        Ok(())
    }

    /// 以 manifest (`plugin.json`) 版本号作为单一正文来源；非空且非 "0.0.0" 时无条件同步
    pub fn fix_version(&mut self, id: &str, ver: &str) {
        if !ver.is_empty() && ver != "0.0.0" {
            if let Some(st) = self.stats.iter_mut().find(|s| s.id == id) {
                st.version = ver.to_string();
            }
        }
    }

    pub fn stats(&self) -> &[PluginStat] {
        &self.stats
    }

    /// (启用数, 总数, degraded 数, 累计错误数)——状态管道与设置页
    pub fn health(&self) -> (usize, usize, usize, u64) {
        let on = self.stats.iter().filter(|s| s.enabled).count();
        let degraded = self.stats.iter().filter(|s| s.degraded).count();
        let errors = self.stats.iter().map(|s| s.error_count).sum();
        (on, self.stats.len(), degraded, errors)
    }

    /// 取走本轮治理事件（main 写进 EventLog 后清空）
    pub fn drain_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    fn mark_timeout(&mut self, idx: usize, hook: &'static str, timeout: Duration) {
        if let Some(w) = self.workers.get_mut(idx) {
            w.timed_out = true;
        }
        let st = &mut self.stats[idx];
        st.degraded = true;
        st.error_count += 1;
        st.last_error = format!(
            "{} 钩子超时（>{:.2}s），已健康降级并跳过后续调度",
            hook,
            timeout.as_secs_f64()
        );
        st.last_error_at = now_epoch();
        let msg = format!(
            "插件 {} {} 超时（>{:.2}s），标记 degraded 并跳过后续调度",
            st.id,
            hook,
            timeout.as_secs_f64()
        );
        self.notices.push(msg);
    }

    fn mark_worker_dead(&mut self, idx: usize, hook: &'static str, detail: &str) {
        if let Some(w) = self.workers.get_mut(idx) {
            w.timed_out = true;
        }
        let st = &mut self.stats[idx];
        st.degraded = true;
        record_error(st, hook, &format!("插件工作线程异常退出: {}", detail));
        let msg = format!("插件 {} 工作线程异常退出，标记 degraded 并跳过后续调度", st.id);
        self.notices.push(msg);
    }

    fn send_cmd(&mut self, idx: usize, cmd: WorkerCmd, hook: &'static str) -> bool {
        match self.workers[idx].cmd_tx.send(cmd) {
            Ok(()) => true,
            Err(e) => {
                self.mark_worker_dead(idx, hook, &e.to_string());
                false
            }
        }
    }

    fn wait_outcome<T>(
        &mut self,
        idx: usize,
        rx: &mpsc::Receiver<T>,
        hook: &'static str,
        timeout: Duration,
    ) -> Option<T> {
        match rx.recv_timeout(timeout) {
            Ok(v) => Some(v),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.mark_timeout(idx, hook, timeout);
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.mark_worker_dead(idx, hook, "通道断开");
                None
            }
        }
    }

    pub fn dispatch_config(&mut self, cfg: &Config) {
        let cfg_arc = Arc::new(cfg.clone());
        let timeout = self.hook_timeout;
        for i in 0..self.workers.len() {
            if self.workers[i].timed_out {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            let t = Instant::now();
            if !self.send_cmd(
                i,
                WorkerCmd::Config {
                    cfg: Arc::clone(&cfg_arc),
                    reply: tx,
                },
                "on_config",
            ) {
                continue;
            }
            let Some(out) = self.wait_outcome(i, &rx, "on_config", timeout) else {
                continue;
            };
            let cost = t.elapsed().as_secs_f64();
            let st = &mut self.stats[i];
            match out.hook {
                Ok(()) => st.tick_fails = 0,
                Err(msg) => record_error(st, "on_config", &msg),
            }
            match out.enabled {
                Ok(v) => st.enabled = v,
                Err(msg) => {
                    st.enabled = false;
                    record_error(st, "enabled", &msg);
                }
            }
            record_cost(st, "on_config", cost);
        }
    }

    pub fn dispatch_session(&mut self, ev: SessionEvent, env: &mut TickEnv) {
        let hook_name = session_hook_name(ev);
        if self.workers.iter().all(|w| w.timed_out) {
            self.after_hooks();
            return;
        }
        let wenv = Arc::new(WorkerEnv::from_tick_env(env));
        let timeout = self.hook_timeout;
        for i in 0..self.workers.len() {
            if self.workers[i].timed_out {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            let t = Instant::now();
            if !self.send_cmd(
                i,
                WorkerCmd::Session {
                    ev,
                    env: Arc::clone(&wenv),
                    reply: tx,
                },
                hook_name,
            ) {
                continue;
            }
            let Some(out) = self.wait_outcome(i, &rx, hook_name, timeout) else {
                continue;
            };
            let cost = t.elapsed().as_secs_f64();
            let st = &mut self.stats[i];
            match out.enabled {
                Some(Err(msg)) => {
                    st.enabled = false;
                    record_error(st, "enabled", &msg);
                    continue;
                }
                Some(Ok(false)) => continue,
                _ => {}
            }
            if let Err(msg) = out.hook {
                record_error(st, hook_name, &msg);
            }
            record_cost(st, hook_name, cost);
        }
        self.after_hooks();
    }

    /// 守护启动钩子（对齐生产 on_start dispatch）
    pub fn dispatch_on_start(&mut self, env: &mut TickEnv) {
        if self.workers.iter().all(|w| w.timed_out) {
            self.after_hooks();
            return;
        }
        let wenv = Arc::new(WorkerEnv::from_tick_env(env));
        let timeout = self.hook_timeout;
        for i in 0..self.workers.len() {
            if self.workers[i].timed_out {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            let t = Instant::now();
            if !self.send_cmd(
                i,
                WorkerCmd::OnStart {
                    env: Arc::clone(&wenv),
                    reply: tx,
                },
                "on_start",
            ) {
                continue;
            }
            let Some(out) = self.wait_outcome(i, &rx, "on_start", timeout) else {
                continue;
            };
            let cost = t.elapsed().as_secs_f64();
            let st = &mut self.stats[i];
            match out.enabled {
                Some(Err(msg)) => {
                    st.enabled = false;
                    record_error(st, "enabled", &msg);
                    continue;
                }
                Some(Ok(false)) => continue,
                _ => {}
            }
            if let Err(msg) = out.hook {
                record_error(st, "on_start", &msg);
            }
            record_cost(st, "on_start", cost);
        }
        self.after_hooks();
    }

    /// 守护退出钩子（对齐生产 on_exit dispatch；契约：单插件 ≤2s）
    /// 所有插件共享 exit_budget 总预算；卡死插件超时后直接放弃等待并记 degraded。
    pub fn dispatch_on_exit(&mut self, reason: &str, log: &dyn Fn(&str)) {
        let deadline = Instant::now() + self.exit_budget;
        let reason_owned = reason.to_string();
        let timeout = self.hook_timeout;
        for i in 0..self.workers.len() {
            if self.workers[i].timed_out {
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let st = &self.stats[i];
                self.notices.push(format!(
                    "退出总预算（{:.2}s）已用尽，跳过插件 {} on_exit",
                    self.exit_budget.as_secs_f64(),
                    st.id
                ));
                break;
            }
            let wait = timeout.min(remaining);
            let (tx, rx) = mpsc::channel();
            let t = Instant::now();
            if !self.send_cmd(
                i,
                WorkerCmd::OnExit {
                    reason: reason_owned.clone(),
                    reply: tx,
                },
                "on_exit",
            ) {
                continue;
            }
            match rx.recv_timeout(wait) {
                Ok(out) => {
                    for line in &out.logs {
                        log(line);
                    }
                    let cost = t.elapsed().as_secs_f64();
                    let st = &mut self.stats[i];
                    if let Err(msg) = out.hook {
                        record_error(st, "on_exit", &msg);
                    }
                    record_cost(st, "on_exit", cost);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.mark_timeout(i, "on_exit", wait);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.mark_worker_dead(i, "on_exit", "通道断开");
                }
            }
        }
        self.after_hooks();
    }

    pub fn dispatch_tick(&mut self, env: &mut TickEnv) {
        self.tick_seq += 1;
        let seq = self.tick_seq;
        if self.workers.iter().all(|w| w.timed_out) {
            self.after_hooks();
            return;
        }
        let wenv = Arc::new(WorkerEnv::from_tick_env(env));
        let timeout = self.hook_timeout;
        for i in 0..self.workers.len() {
            if self.workers[i].timed_out {
                continue;
            }
            // 降频：连败后每 TICK_SKIP_ROUNDS 轮才试一次
            if self.stats[i].tick_fails >= TICK_FAIL_DEGRADE && seq % TICK_SKIP_ROUNDS != 0 {
                self.stats[i].tick_skipped += 1;
                continue;
            }
            let (tx, rx) = mpsc::channel();
            let t = Instant::now();
            if !self.send_cmd(
                i,
                WorkerCmd::Tick {
                    env: Arc::clone(&wenv),
                    reply: tx,
                },
                "on_tick",
            ) {
                continue;
            }
            let Some(out) = self.wait_outcome(i, &rx, "on_tick", timeout) else {
                continue;
            };
            let cost = t.elapsed().as_secs_f64();
            let mut degrade_notice: Option<String> = None;
            {
                let st = &mut self.stats[i];
                match out.enabled {
                    Some(Err(msg)) => {
                        st.enabled = false;
                        record_error(st, "enabled", &msg);
                        continue;
                    }
                    Some(Ok(false)) => continue,
                    _ => {}
                }
                match out.hook {
                    Ok(()) => {
                        st.ticks += 1;
                        st.tick_fails = 0;
                    }
                    Err(msg) => {
                        st.ticks += 1;
                        st.tick_fails += 1;
                        record_error(st, "on_tick", &msg);
                        if st.tick_fails == TICK_FAIL_DEGRADE {
                            degrade_notice = Some(format!(
                                "插件 {} on_tick 连续失败 {} 次，降频为每 {} 轮一次",
                                st.id, st.tick_fails, TICK_SKIP_ROUNDS
                            ));
                        }
                    }
                }
                record_cost(st, "on_tick", cost);
            }
            if let Some(n) = degrade_notice {
                self.notices.push(n);
            }
        }
        self.after_hooks();
    }

    /// degraded 判定与治理事件（在进入可变借用的主循环外执行）
    fn after_hooks(&mut self) {
        let mut msgs: Vec<String> = Vec::new();
        for st in self.stats.iter_mut() {
            if st.slow_streak >= HOOK_SLOW_DEGRADE && !st.degraded {
                st.degraded = true;
                msgs.push(format!(
                    "插件 {} 的 {} 连续 {} 次超过 {:.1}s（最近 {:.2}s），标记 degraded",
                    st.id, st.slow_hook, st.slow_streak, HOOK_SLOW_SEC, st.slow_sec
                ));
            }
        }
        self.notices.extend(msgs);
    }

    /// plugins_state.json 的 plugins 数组（纯函数，供落盘与 golden 快照共用）
    fn state_rows(stats: &[PluginStat]) -> Vec<serde_json::Value> {
        stats
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "version": s.version,
                    "status": s.status(),
                    "detail": if s.degraded { "钩子连续超时" } else { "" },
                    "error_count": s.error_count,
                    "last_error": s.last_error,
                    "last_error_at": s.last_error_at,
                    "ticks": s.ticks,
                    "slow_hook": s.slow_hook,
                    "slow_sec": (s.slow_sec * 1000.0).round() / 1000.0,
                    "slow_count": s.slow_count,
                    "enabled": s.enabled,
                    "tick_skipped": s.tick_skipped,
                })
            })
            .collect()
    }

    /// 落盘 plugins_state.json（格式对齐生产，面板可直接读；内容未变且文件仍在时跳过写盘）
    pub fn write_state(&self, app_dir: &Path) {
        let dir = app_dir.join("data");
        let path = dir.join("plugins_state.json");
        let plugins = Self::state_rows(&self.stats);
        let key = serde_json::Value::Array(plugins.clone()).to_string();
        {
            let prev = self.last_state_json.lock().unwrap_or_else(|e| e.into_inner());
            if *prev == key && path.is_file() {
                return;
            }
        }
        let _ = std::fs::create_dir_all(&dir);
        let doc = serde_json::json!({
            "generated_at": now_epoch(),
            "guard_pid": std::process::id(),
            "api": 1,
            "engine": "rust-cdylib/zip",
            "plugins": plugins,
        });
        let tmp = dir.join("plugins_state.json.tmp");
        if std::fs::write(&tmp, doc.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
            *self.last_state_json.lock().unwrap_or_else(|e| e.into_inner()) = key;
        }
    }
}

/// 插件元数据方法（id / version / enabled）是第三方代码，统一在 catch_unwind 内调用。
fn plugin_call_id(p: &dyn Plugin) -> Result<&'static str, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.id()))
        .map_err(|e| format!("id() panic: {}", panic_text(&e)))
}

fn plugin_call_version(p: &dyn Plugin) -> Result<&'static str, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.version()))
        .map_err(|e| format!("version() panic: {}", panic_text(&e)))
}

fn plugin_call_enabled(p: &dyn Plugin) -> Result<bool, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.enabled()))
        .map_err(|e| format!("enabled() panic: {}", panic_text(&e)))
}

fn session_hook_name(ev: SessionEvent) -> &'static str {
    match ev {
        SessionEvent::Start => "on_session_start",
        SessionEvent::Resume => "on_session_resume",
        SessionEvent::End => "on_session_end",
    }
}

/// 把 panic payload 压成一行（String(&str) 两种常见形态都覆盖）
fn panic_text(e: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = e.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn record_error(st: &mut PluginStat, hook: &str, msg: &str) {
    st.error_count += 1;
    st.last_error = format!("{}: {}", hook, msg);
    st.last_error_at = now_epoch();
}

fn record_cost(st: &mut PluginStat, hook: &'static str, cost: f64) {
    if cost >= HOOK_SLOW_SEC {
        st.slow_hook = hook;
        st.slow_sec = cost;
        st.slow_count += 1;
        st.slow_streak += 1;
    } else {
        st.slow_streak = 0;
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    /// 会 panic 的假插件：验证 panic 不穿透 dispatch
    struct BoomPlugin {
        ticks: Cell<u64>,
    }

    impl Plugin for BoomPlugin {
        fn id(&self) -> &'static str {
            "boom"
        }
        fn enabled(&self) -> bool {
            true
        }
        fn on_config(&mut self, _cfg: &Config) {}
        fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}
        fn on_tick(&mut self, _env: &mut TickEnv) {
            self.ticks.set(self.ticks.get() + 1);
            panic!("boom on_tick");
        }
    }

    /// id/version/enabled 这三个元数据方法会 panic 的插件，用于验证边界保护。
    struct MetaPanicPlugin {
        mode: &'static str,
        panic_enabled: Arc<AtomicBool>,
    }

    impl MetaPanicPlugin {
        fn new(mode: &'static str) -> Self {
            MetaPanicPlugin {
                mode,
                panic_enabled: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl Plugin for MetaPanicPlugin {
        fn id(&self) -> &'static str {
            if self.mode == "id" {
                panic!("boom id");
            }
            "meta"
        }
        fn version(&self) -> &'static str {
            if self.mode == "version" {
                panic!("boom version");
            }
            "1.0.0"
        }
        fn enabled(&self) -> bool {
            if self.mode == "enabled" || self.panic_enabled.load(Ordering::SeqCst) {
                panic!("boom enabled");
            }
            true
        }
        fn on_config(&mut self, _cfg: &Config) {}
        fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}
        fn on_tick(&mut self, _env: &mut TickEnv) {}
    }

    /// v0.9.5：plugins_state.json 行结构 golden 快照。覆盖 ok / degraded / error 三态，
    /// 防止字段名或 slow_sec 取值精度被无意改动（面板直接消费这些键）。
    #[test]
    fn snapshot_plugins_state_rows() {
        let mut ok = PluginStat::new("ok_plugin", "1.2.3", true);
        ok.ticks = 120;
        let mut degraded = PluginStat::new("slow_plugin", "2.0.0", true);
        degraded.degraded = true;
        degraded.slow_hook = "on_tick";
        degraded.slow_sec = 1.23456;
        degraded.slow_count = 7;
        let mut error = PluginStat::new("bad_plugin", "0.9.0", false);
        error.error_count = 4;
        error.tick_fails = 3;
        error.last_error = "panic in hook".into();
        error.last_error_at = 1700000000.5;
        error.tick_skipped = 11;
        let rows = PluginHost::state_rows(&[ok, degraded, error]);
        insta::assert_json_snapshot!("plugins_state_rows", rows);
    }

    fn env_for<'a>(snap: &'a ProcSnapshot, log: &'a EventLog, dir: &'a Path) -> TickEnv<'a> {
        TickEnv {
            snapshot: snap,
            log,
            app_dir: dir,
            session_active: false,
            now: Instant::now(),
        }
    }

    #[test]
    fn panic_in_tick_is_isolated_and_counted() {
        let mut host = PluginHost::with_plugins(vec![Box::new(BoomPlugin {
            ticks: Cell::new(0),
        })]);
        let snap = ProcSnapshot { entries: Vec::new() };
        let dir = std::env::temp_dir().join("wbox-rs-test-plugin-governance");
        std::fs::create_dir_all(&dir).unwrap();
        let log = EventLog::new(&dir);
        let mut env = env_for(&snap, &log, &dir);
        // 4 轮：前 3 轮失败，第 4 轮起降频（seq%3 != 0 时跳过）
        for _ in 0..4 {
            host.dispatch_tick(&mut env);
        }
        assert_eq!(host.stats[0].error_count, 3, "三次连败都要计数");
        assert_eq!(host.stats[0].tick_fails, 3);
        assert!(host.stats[0].tick_skipped >= 1, "降频生效后应有跳过轮次");
        assert!(host.drain_notices().iter().any(|n| n.contains("降频")));
    }

    #[test]
    fn metadata_panics_are_caught_in_push_and_with_plugins() {
        let mut host = PluginHost::with_plugins(vec![
            Box::new(MetaPanicPlugin::new("id")),
            Box::new(MetaPanicPlugin::new("version")),
            Box::new(MetaPanicPlugin::new("enabled")),
        ]);
        assert_eq!(host.stats.len(), 0, "元数据 panic 的插件不能加入宿主");
        assert_eq!(host.ids().len(), 0);
        assert_eq!(host.drain_notices().len(), 3, "三个插件都必须记录跳过原因");

        let mut host = PluginHost::with_plugins(Vec::new());
        let err = host.push(Box::new(MetaPanicPlugin::new("id"))).unwrap_err();
        assert!(err.contains("id() panic"), "{}", err);
        let err = host.push(Box::new(MetaPanicPlugin::new("version"))).unwrap_err();
        assert!(err.contains("version() panic"), "{}", err);
        let err = host.push(Box::new(MetaPanicPlugin::new("enabled"))).unwrap_err();
        assert!(err.contains("enabled() panic"), "{}", err);
        assert_eq!(host.stats.len(), 0);
    }

    #[test]
    fn enabled_panic_is_caught_during_dispatch() {
        let flag = Arc::new(AtomicBool::new(false));
        let plugin = MetaPanicPlugin {
            mode: "ok",
            panic_enabled: Arc::clone(&flag),
        };
        let mut host = PluginHost::with_plugins(vec![Box::new(plugin)]);
        assert_eq!(host.stats.len(), 1, "初始 enabled=true 应能正常加入");

        let snap = ProcSnapshot { entries: Vec::new() };
        let dir = std::env::temp_dir().join("wbox-rs-test-plugin-meta-panic");
        std::fs::create_dir_all(&dir).unwrap();
        let log = EventLog::new(&dir);
        let mut env = env_for(&snap, &log, &dir);

        flag.store(true, Ordering::SeqCst);
        host.dispatch_config(&Config::default());
        assert!(
            host.stats[0].last_error.contains("enabled() panic"),
            "dispatch_config 的 enabled() panic 必须被隔离: {}",
            host.stats[0].last_error
        );
        let errors_after_config = host.stats[0].error_count;
        assert!(errors_after_config >= 1);
        assert!(!host.stats[0].enabled, "enabled panic 后按禁用处理");

        host.dispatch_session(SessionEvent::Start, &mut env);
        host.dispatch_on_start(&mut env);
        host.dispatch_tick(&mut env);
        assert!(
            host.stats[0].error_count > errors_after_config,
            "session/on_start/tick 的 enabled() panic 也必须计数且不穿透"
        );
        assert!(host.stats[0].last_error.contains("enabled() panic"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn release_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
        let (m, c) = &**gate;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
        c.notify_all();
    }

    fn wait_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
        let (m, c) = &**gate;
        let mut open = m.lock().unwrap_or_else(|e| e.into_inner());
        while !*open {
            open = c.wait(open).unwrap_or_else(|e| e.into_inner());
        }
    }

    struct BlockingTickPlugin {
        calls: Arc<AtomicUsize>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Plugin for BlockingTickPlugin {
        fn id(&self) -> &'static str {
            "blocking_tick"
        }
        fn enabled(&self) -> bool {
            true
        }
        fn on_config(&mut self, _cfg: &Config) {}
        fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}
        fn on_tick(&mut self, _env: &mut TickEnv) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            wait_gate(&self.gate);
        }
    }

    struct HealthyTickPlugin {
        ticks: Arc<AtomicUsize>,
    }

    impl Plugin for HealthyTickPlugin {
        fn id(&self) -> &'static str {
            "healthy_tick"
        }
        fn enabled(&self) -> bool {
            true
        }
        fn on_config(&mut self, _cfg: &Config) {}
        fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}
        fn on_tick(&mut self, _env: &mut TickEnv) {
            self.ticks.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct BlockingExitPlugin {
        entered: Arc<AtomicUsize>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Plugin for BlockingExitPlugin {
        fn id(&self) -> &'static str {
            "blocking_exit"
        }
        fn enabled(&self) -> bool {
            true
        }
        fn on_config(&mut self, _cfg: &Config) {}
        fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}
        fn on_tick(&mut self, _env: &mut TickEnv) {}
        fn on_exit(&mut self, _reason: &str, _log: &dyn Fn(&str)) {
            self.entered.fetch_add(1, Ordering::SeqCst);
            wait_gate(&self.gate);
        }
    }

    struct HealthyExitPlugin {
        msg: &'static str,
    }

    impl Plugin for HealthyExitPlugin {
        fn id(&self) -> &'static str {
            "healthy_exit"
        }
        fn enabled(&self) -> bool {
            true
        }
        fn on_config(&mut self, _cfg: &Config) {}
        fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}
        fn on_tick(&mut self, _env: &mut TickEnv) {}
        fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
            log(self.msg);
        }
    }

    /// 阻塞 Mock 插件单测 1：on_tick 阻塞时 dispatch_tick 按超时阈值返回；
    /// 超时插件降级并跳过后续调度；其它健康插件继续正常 tick（不 TerminateThread）。
    #[test]
    fn blocking_on_tick_times_out_degrades_skips_and_healthy_plugin_keeps_ticking() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let healthy_ticks = Arc::new(AtomicUsize::new(0));
        let mut host = PluginHost::with_plugins(vec![
            Box::new(BlockingTickPlugin {
                calls: Arc::clone(&calls),
                gate: Arc::clone(&gate),
            }),
            Box::new(HealthyTickPlugin {
                ticks: Arc::clone(&healthy_ticks),
            }),
        ])
        .with_timeouts(Duration::from_millis(80), Duration::from_millis(250));
        let snap = ProcSnapshot { entries: Vec::new() };
        let dir = std::env::temp_dir().join(format!(
            "wbox-rs-test-plugin-block-tick-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = EventLog::new(&dir);
        let mut env = env_for(&snap, &log, &dir);

        let t = Instant::now();
        host.dispatch_tick(&mut env);
        let elapsed = t.elapsed();
        assert!(
            elapsed >= Duration::from_millis(60) && elapsed < Duration::from_millis(600),
            "dispatch_tick 应按 80ms 超时阈值及时返回，实测 {:?}",
            elapsed
        );
        assert!(host.stats[0].degraded, "超时插件必须标记 degraded");
        assert!(
            host.stats[0].last_error.contains("on_tick 钩子超时")
                && host.stats[0].last_error.contains("跳过后续调度"),
            "last_error={}",
            host.stats[0].last_error
        );
        assert_eq!(
            healthy_ticks.load(Ordering::SeqCst),
            1,
            "其它健康插件必须继续正常 tick"
        );
        assert!(!host.stats[1].degraded);
        assert_eq!(host.health().2, 1, "health 必须上报 degraded 插件数");
        assert!(
            host.drain_notices()
                .iter()
                .any(|n| n.contains("超时") && n.contains("跳过后续调度")),
            "超时降级必须有显著治理告警"
        );

        let t2 = Instant::now();
        host.dispatch_tick(&mut env);
        assert!(
            t2.elapsed() < Duration::from_millis(300),
            "后续 tick 必须跳过已超时插件，不能再次等待 {:?}",
            t2.elapsed()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "超时插件后续调度必须跳过（不再调用其 on_tick）"
        );
        assert_eq!(healthy_ticks.load(Ordering::SeqCst), 2);
        assert!(!host.stats[0].last_error.is_empty());

        // 放行 worker 线程，避免残留阻塞线程；host drop 会关闭通道让线程退出。
        release_gate(&gate);
        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 阻塞 Mock 插件单测 2a：on_exit 阻塞按单钩子超时返回，其它健康插件仍可完成退出日志。
    #[test]
    fn blocking_on_exit_times_out_and_healthy_plugin_still_runs() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::new(AtomicUsize::new(0));
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut host = PluginHost::with_plugins(vec![
            Box::new(BlockingExitPlugin {
                entered: Arc::clone(&entered),
                gate: Arc::clone(&gate),
            }),
            Box::new(HealthyExitPlugin {
                msg: "healthy-exit-log",
            }),
        ])
        .with_timeouts(Duration::from_millis(120), Duration::from_millis(800));
        let logs_cb = Arc::clone(&logs);
        let t = Instant::now();
        host.dispatch_on_exit("test", &|s| {
            logs_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(s.to_string());
        });
        let elapsed = t.elapsed();
        assert!(
            elapsed >= Duration::from_millis(90) && elapsed < Duration::from_millis(700),
            "on_exit 阻塞必须在预算内返回，实测 {:?}",
            elapsed
        );
        assert!(host.stats[0].degraded);
        assert!(
            host.stats[0].last_error.contains("on_exit 钩子超时"),
            "last_error={}",
            host.stats[0].last_error
        );
        assert_eq!(entered.load(Ordering::SeqCst), 1);
        assert!(
            logs.lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|l| l == "healthy-exit-log"),
            "超时插件后健康插件仍应执行 on_exit 并回放日志"
        );
        release_gate(&gate);
        drop(host);
    }

    /// 阻塞 Mock 插件单测 2b：on_exit 总预算独立于单钩子超时；连续卡死插件也不会拖死退出。
    #[test]
    fn blocking_on_exit_respects_total_budget_not_hook_timeout() {
        let gate1 = Arc::new((Mutex::new(false), Condvar::new()));
        let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
        let entered1 = Arc::new(AtomicUsize::new(0));
        let entered2 = Arc::new(AtomicUsize::new(0));
        let mut host = PluginHost::with_plugins(vec![
            Box::new(BlockingExitPlugin {
                entered: Arc::clone(&entered1),
                gate: Arc::clone(&gate1),
            }),
            Box::new(BlockingExitPlugin {
                entered: Arc::clone(&entered2),
                gate: Arc::clone(&gate2),
            }),
        ])
        .with_timeouts(Duration::from_secs(5), Duration::from_millis(150));
        let t = Instant::now();
        host.dispatch_on_exit("test", &|_| {});
        let elapsed = t.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "退出总预算 150ms 必须压过 5s 单钩子超时，实测 {:?}",
            elapsed
        );
        assert!(host.stats[0].degraded);
        assert!(host.stats[0].last_error.contains("on_exit 钩子超时"));
        assert_eq!(entered1.load(Ordering::SeqCst), 1);
        assert!(
            host.notices
                .iter()
                .any(|n| n.contains("超时") || n.contains("退出总预算")),
            "notices={:?}",
            host.notices
        );
        release_gate(&gate1);
        release_gate(&gate2);
        drop(host);
    }

}
