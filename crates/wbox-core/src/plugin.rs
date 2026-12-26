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
use crate::procs::ProcSnapshot;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 钩子告警线（生产 HOOK_SLOW_SEC = 5.0）
pub const HOOK_SLOW_SEC: f64 = 5.0;
/// 连续超线多少次判定 degraded（生产 HOOK_SLOW_DEGRADE）
pub const HOOK_SLOW_DEGRADE: u32 = 3;
/// on_tick 连续失败多少次开始降频（生产 TICK_FAIL_DEGRADE）
pub const TICK_FAIL_DEGRADE: u32 = 3;
/// 降频后每多少轮才跑一次（生产 TICK_SKIP_ROUNDS）
pub const TICK_SKIP_ROUNDS: u64 = 3;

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

/// 分发器：依次调 on_config / on_session / on_tick，单插件故障被隔离并计入状态
pub struct PluginHost {
    plugins: Vec<Box<dyn Plugin>>,
    stats: Vec<PluginStat>,
    tick_seq: u64,
    /// 治理事件（降频/degraded），由 main 取走写日志
    notices: Vec<String>,
    /// 上次落盘的 plugins JSON 快照串（未变化且目标文件存在时跳过写盘）
    last_state_json: std::sync::Mutex<String>,
}

impl PluginHost {
    /// 由加载器组装（内置 build_all 已被 zip 化取代）
    pub fn with_plugins(plugins: Vec<Box<dyn Plugin>>) -> Self {
        let mut host = PluginHost {
            plugins: Vec::new(),
            stats: Vec::new(),
            tick_seq: 0,
            notices: Vec::new(),
            last_state_json: std::sync::Mutex::new(String::new()),
        };
        for p in plugins {
            if let Err(e) = host.push(p) {
                host.notices.push(format!("插件元数据读取失败（已跳过）: {}", e));
            }
        }
        host
    }

    pub fn ids(&self) -> Vec<String> {
        self.plugins
            .iter()
            .enumerate()
            .map(|(i, p)| match plugin_call_id(&**p) {
                Ok(id) => id.to_string(),
                // 元数据方法 panic 时回退到 push 时保存的 id，避免再次穿透到调用方。
                Err(_) => self.stats.get(i).map(|s| s.id.clone()).unwrap_or_default(),
            })
            .collect()
    }

    /// 追加插件并按其自报 id/version/enabled 建运行状态。
    /// 第三方插件的这几个方法也可能 panic；任一失败则不加入宿主并返回 Err。
    pub fn push(&mut self, p: Box<dyn Plugin>) -> Result<(), String> {
        let id = plugin_call_id(&*p)?;
        let version = plugin_call_version(&*p)?;
        let enabled = plugin_call_enabled(&*p)?;
        let st = PluginStat::new(id, version, enabled);
        self.stats.push(st);
        self.plugins.push(p);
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

    pub fn get(&mut self, id: &str) -> Option<&mut Box<dyn Plugin>> {
        let idx = self.plugins.iter().position(|p| {
            matches!(plugin_call_id(&**p), Ok(pid) if pid == id)
        })?;
        self.plugins.get_mut(idx)
    }

    pub fn dispatch_config(&mut self, cfg: &Config) {
        let (plugins, stats) = (&mut self.plugins, &mut self.stats);
        for i in 0..plugins.len() {
            let p = &mut plugins[i];
            let st = &mut stats[i];
            let t = Instant::now();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_config(cfg))) {
                Ok(()) => {
                    st.tick_fails = 0;
                }
                Err(e) => {
                    record_error(st, "on_config", &panic_text(&e));
                }
            }
            match plugin_call_enabled(&**p) {
                Ok(v) => st.enabled = v,
                Err(e) => {
                    st.enabled = false;
                    record_error(st, "enabled", &e);
                }
            }
            let cost = t.elapsed().as_secs_f64();
            record_cost(st, "on_config", cost);
        }
    }

    pub fn dispatch_session(&mut self, ev: SessionEvent, env: &mut TickEnv) {        let (plugins, stats) = (&mut self.plugins, &mut self.stats);
        for i in 0..plugins.len() {
            let p = &mut plugins[i];
            let st = &mut stats[i];
            if !enabled_or_record(&**p, st) {
                continue;
            }
            let t = Instant::now();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_session(ev, env))) {
                Ok(()) => {}
                Err(e) => record_error(st, "on_session", &panic_text(&e)),
            }
            let cost = t.elapsed().as_secs_f64();
            record_cost(st, session_hook_name(ev), cost);
        }
        self.after_hooks();
    }

    /// 守护启动钩子（对齐生产 on_start dispatch）
    pub fn dispatch_on_start(&mut self, env: &mut TickEnv) {
        let (plugins, stats) = (&mut self.plugins, &mut self.stats);
        for i in 0..plugins.len() {
            let p = &mut plugins[i];
            let st = &mut stats[i];
            if !enabled_or_record(&**p, st) {
                continue;
            }
            let t = Instant::now();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_start(env))) {
                Ok(()) => {}
                Err(e) => record_error(st, "on_start", &panic_text(&e)),
            }
            let cost = t.elapsed().as_secs_f64();
            record_cost(st, "on_start", cost);
        }
        self.after_hooks();
    }

    /// 守护退出钩子（对齐生产 on_exit dispatch；契约：单插件 ≤2s）
    pub fn dispatch_on_exit(&mut self, reason: &str, log: &dyn Fn(&str)) {
        let (plugins, stats) = (&mut self.plugins, &mut self.stats);
        for i in 0..plugins.len() {
            let p = &mut plugins[i];
            let st = &mut stats[i];
            let t = Instant::now();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                p.on_exit(reason, log)
            })) {
                Ok(()) => {}
                Err(e) => record_error(st, "on_exit", &panic_text(&e)),
            }
            let cost = t.elapsed().as_secs_f64();
            record_cost(st, "on_exit", cost);
        }
        self.after_hooks();
    }

    pub fn dispatch_tick(&mut self, env: &mut TickEnv) {
        self.tick_seq += 1;
        let seq = self.tick_seq;
        let (plugins, stats, notices) = (&mut self.plugins, &mut self.stats, &mut self.notices);
        for i in 0..plugins.len() {
            let p = &mut plugins[i];
            let st = &mut stats[i];
            if !enabled_or_record(&**p, st) {
                continue;
            }
            // 降频：连败后每 TICK_SKIP_ROUNDS 轮才试一次
            if st.tick_fails >= TICK_FAIL_DEGRADE && seq % TICK_SKIP_ROUNDS != 0 {
                st.tick_skipped += 1;
                continue;
            }
            let t = Instant::now();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_tick(env))) {
                Ok(()) => {
                    st.ticks += 1;
                    st.tick_fails = 0;
                }
                Err(e) => {
                    st.ticks += 1;
                    st.tick_fails += 1;
                    record_error(st, "on_tick", &panic_text(&e));
                    if st.tick_fails == TICK_FAIL_DEGRADE {
                        notices.push(format!(
                            "插件 {} on_tick 连续失败 {} 次，降频为每 {} 轮一次",
                            st.id, st.tick_fails, TICK_SKIP_ROUNDS
                        ));
                    }
                }
            }
            let cost = t.elapsed().as_secs_f64();
            record_cost(st, "on_tick", cost);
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

/// dispatch 前的 enabled() 守卫：panic 只记错误并按禁用处理，不穿透。
fn enabled_or_record(p: &dyn Plugin, st: &mut PluginStat) -> bool {
    match plugin_call_enabled(p) {
        Ok(v) => v,
        Err(e) => {
            st.enabled = false;
            record_error(st, "enabled", &e);
            false
        }
    }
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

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
        let mut host = PluginHost {
            plugins: vec![Box::new(BoomPlugin { ticks: Cell::new(0) })],
            stats: vec![PluginStat::new("boom", "1.0.0", true)],
            tick_seq: 0,
            notices: Vec::new(),
            last_state_json: std::sync::Mutex::new(String::new()),
        };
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

}
