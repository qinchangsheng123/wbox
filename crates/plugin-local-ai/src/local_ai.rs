// 本地 AI 按需启停：移植生产 local_ai v1.0.4 语义
//
// 请求方写信号文件 {"action":"start",...} → 拉起 llama-server → 轮询 /health 就绪
// → 写 ready.json → 信号消失 + /slots 全空闲持续 idle_timeout_sec → 关闭。
// 安全边界逐条继承：
//   1. 只终止本插件拉起的 PID；外部服务 state=external 永不关闭（只清状态回 idle）
//   2. on_tick 只做轻量 stat/状态判断；进程启动、HTTP 探测、关闭都在后台线程
//   3. HTTP 探测沿用系统 curl.exe（对齐生产 v1.0.3+，带 CREATE_NO_WINDOW 防黑框闪烁）
//   4. external 连续 3 次探测失败判定服务消失 → 回 idle（v1.0.4 修复的死胡同）

use wbox_core::config::{Config, LocalAiConf};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const EXTERNAL_LOST_STREAK: u32 = 3;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const READY_NAME: &str = "local_ai_ready.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum St {
    Idle,
    Starting,
    Ready,
    External,
    Stopping,
    Error,
}

pub struct Inner {
    pub state: Mutex<St>,
    pub child: Mutex<Option<std::process::Child>>,
    pub busy: AtomicBool,
    pub healthy: AtomicBool,
    pub probe_fail: AtomicU32,
    pub last_probe: Mutex<Option<Instant>>,
    pub error_since: Mutex<Option<Instant>>,
    pub idle_since: Mutex<Option<Instant>>,
    pub log: wbox_core::events::EventLog,
    pub cfg: Mutex<LocalAiConf>,
}

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn set_state(&self, s: St) {
        *lock_or(&self.state) = s;
        *lock_or(&self.error_since) = if s == St::Error { Some(Instant::now()) } else { None };
    }
    fn state(&self) -> St {
        *lock_or(&self.state)
    }
    fn try_begin_start(&self) -> bool {
        let mut g = lock_or(&self.state);
        if *g == St::Idle {
            *g = St::Starting;
            true
        } else {
            false
        }
    }
    fn log(&self, msg: &str) {
        self.log.write("local_ai", msg);
    }
    fn cfg(&self) -> LocalAiConf {
        lock_or(&self.cfg).clone()
    }
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(LocalAiPlugin {
        inner: None,
        pending_cfg: None,
    })
}

pub struct LocalAiPlugin {
    inner: Option<Arc<Inner>>,
    pending_cfg: Option<LocalAiConf>,
}

fn now_f() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 纯函数：构造 llama-server 命令行（对齐生产 on_config 的 _args）
pub fn server_args(cfg: &LocalAiConf) -> Vec<String> {
    let mut args = vec![
        cfg.exe_path.clone(),
        "-m".into(),
        cfg.model_path.clone(),
    ];
    if !cfg.mmproj_path.trim().is_empty() {
        args.push("--mmproj".into());
        args.push(cfg.mmproj_path.clone());
    }
    args.extend([
        "--reasoning".into(),
        "off".into(),
        "--alias".into(),
        "qwen3.5-9b,qwen35-9b-heretic".into(),
        "-ngl".into(),
        cfg.n_gpu_layers.to_string(),
        "-c".into(),
        cfg.ctx_size.to_string(),
        "-np".into(),
        "1".into(),
        "--jinja".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        cfg.port.to_string(),
        "--temp".into(),
        "0.7".into(),
        "--top-p".into(),
        "0.8".into(),
        "--top-k".into(),
        "20".into(),
        "--min-p".into(),
        "0.0".into(),
        "--presence-penalty".into(),
        "1.5".into(),
    ]);
    args
}

/// 纯函数：解析信号文件内容。坏文件当无请求（不拉起服务）。
pub fn parse_signal(text: &str) -> Option<serde_json::Value> {
    let obj: serde_json::Value = serde_json::from_str(text).ok()?;
    if obj.get("action")?.as_str()? != "start" {
        return None;
    }
    Some(obj)
}

/// 用 curl.exe 取本地 HTTP JSON（对齐生产 _http_json）
fn http_json(port: u16, path: &str, timeout_sec: u64) -> Result<serde_json::Value, String> {
    let url = format!("http://127.0.0.1:{}{}", port, path);
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let curl = {
        let p = Path::new(&windir).join("System32").join("curl.exe");
        if p.is_file() {
            p.to_string_lossy().to_string()
        } else {
            "curl.exe".into()
        }
    };
    let out = std::process::Command::new(curl)
        .args(["-s", "--noproxy", "*", "--max-time", &timeout_sec.to_string(), &url])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("curl exit {}", out.status));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

fn write_ready(cfg: &LocalAiConf, status: &str, extra: &[(&str, serde_json::Value)]) {
    let mut obj = serde_json::json!({"status": status, "at": now_f(), "plugin": "local_ai"});
    if let Some(map) = obj.as_object_mut() {
        for (k, v) in extra {
            map.insert(k.to_string(), v.clone());
        }
    }
    let path: PathBuf = Path::new(&cfg.signal_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(READY_NAME);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, obj.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn health_ok(cfg: &LocalAiConf) -> bool {
    http_json(cfg.port, "/health", 2)
        .ok()
        .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s == "ok"))
        .unwrap_or(false)
}

/// 终止自己拉起的服务（只碰自己 Popen 出来的 PID）
fn terminate_own(inner: &Inner, quick: bool) {
    let mut guard = lock_or(&inner.child);
    if let Some(c) = guard.as_mut() {
        let _ = c.kill();
        if !quick {
            let _ = c.wait();
        }
    }
    *guard = None;
}

/// 后台：拉起服务并等就绪。先探测外部服务，有则不接管、不关闭。
fn do_start(inner: Arc<Inner>) {
    inner.set_state(St::Starting);
    let cfg = inner.cfg();
    if !cfg.enabled {
        inner.set_state(St::Idle);
        return;
    }
    if health_ok(&cfg) {
        write_ready(&cfg, "ready", &[("pid", 0.into()), ("external", true.into())]);
        inner.set_state(St::External);
        inner.log("本地 AI 服务已由外部启动，插件只等待请求、不接管关闭");
        return;
    }
    write_ready(&cfg, "starting", &[]);
    let cold_start = Instant::now();
    let args = server_args(&cfg);
    let spawned = std::process::Command::new(&args[0])
        .args(&args[1..])
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let child = match spawned {
        Ok(c) => c,
        Err(e) => {
            write_ready(&cfg, "error", &[("error", e.to_string().into())]);
            inner.set_state(St::Error);
            inner.log(&format!("拉起本地 AI 失败：{}", e));
            return;
        }
    };
    let pid = child.id();
    *lock_or(&inner.child) = Some(child);

    let deadline = Instant::now() + std::time::Duration::from_secs(cfg.startup_timeout_sec);
    let mut ok = false;
    while Instant::now() < deadline {
        if !inner.cfg().enabled {
            terminate_own(&inner, true);
            inner.set_state(St::Idle);
            return;
        }
        let alive = lock_or(&inner.child)
            .as_mut()
            .map(|c| c.try_wait().map(|s| s.is_none()).unwrap_or(true))
            .unwrap_or(false);
        if !alive {
            break;
        }
        if health_ok(&cfg) {
            ok = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if !inner.cfg().enabled {
        terminate_own(&inner, true);
        inner.set_state(St::Idle);
        return;
    }
    if ok {
        inner.set_state(St::Ready);
        write_ready(&cfg, "ready", &[("pid", pid.into()), ("port", cfg.port.into())]);
        inner.log(&format!("本地 AI 已就绪：pid={}，冷启动 {:.1}s（上下文 {}）", pid, cold_start.elapsed().as_secs_f64(), cfg.ctx_size));
    } else {
        terminate_own(&inner, false);
        inner.set_state(St::Error);
        write_ready(&cfg, "error", &[("error", "startup timeout or process exited".into())]);
        inner.log("本地 AI 启动超时/退出，已终止本次拉起的进程");
    }
}

/// 后台：关闭自己拉起的服务；external 只回 idle 不碰进程
fn do_stop(inner: Arc<Inner>, quick: bool) {
    let st = {
        let mut g = lock_or(&inner.state);
        if *g == St::Idle || *g == St::Stopping {
            return;
        }
        let prev = *g;
        *g = St::Stopping;
        *lock_or(&inner.error_since) = None;
        prev
    };
    let cfg = inner.cfg();
    if st == St::External {
        write_ready(&cfg, "stopped", &[("external", true.into())]);
    } else if st != St::Error {
        let pid = lock_or(&inner.child).as_ref().map(|c| c.id());
        terminate_own(&inner, quick);
        write_ready(&cfg, "stopped", &[]);
        inner.log(&format!("本地 AI 已关闭：pid={}（空闲超时或插件退出）", pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())));
    } else {
        terminate_own(&inner, true);
        write_ready(&cfg, "stopped", &[]);
    }
    inner.set_state(St::Idle);
    inner.busy.store(false, Ordering::SeqCst);
    *lock_or(&inner.idle_since) = None;
}

/// 后台：探测 /slots；失败一律当不健康、不繁忙
fn do_probe(inner: Arc<Inner>) {
    let cfg = inner.cfg();
    match http_json(cfg.port, "/slots", 2) {
        Ok(v) => {
            let busy = v
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .any(|s| s.get("is_processing").and_then(|b| b.as_bool()).unwrap_or(false))
                })
                .unwrap_or(false);
            inner.busy.store(busy, Ordering::SeqCst);
            inner.healthy.store(true, Ordering::SeqCst);
            inner.probe_fail.store(0, Ordering::SeqCst);
        }
        Err(_) => {
            inner.healthy.store(false, Ordering::SeqCst);
            inner.busy.store(false, Ordering::SeqCst);
            inner.probe_fail.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Plugin for LocalAiPlugin {
    fn id(&self) -> &'static str {
        "local_ai"
    }
    fn enabled(&self) -> bool {
        self.inner
            .as_ref()
            .map(|i| i.cfg().enabled)
            // inner 惰性初始化前回落到 pending_cfg，否则 dispatch_tick 永远跳过、
            // inner 永远建不起来（v0.3.1 真机实验发现的死锁）
            .or_else(|| self.pending_cfg.as_ref().map(|c| c.enabled))
            .unwrap_or(false)
    }

    fn on_config(&mut self, cfg: &Config) {
        // Inner 已存在时只更新配置（线程持有 Arc，不重建）；没有则挂起等 on_tick 建
        // R10/P-B4：热禁用时 dispatch_tick 会跳过 on_tick，因此必须在 on_config 内直接触发停机收尾
        match self.inner.as_ref() {
            Some(i) => {
                *lock_or(&i.cfg) = cfg.local_ai.clone();
                if !cfg.local_ai.enabled && i.state() != St::Idle {
                    let me2 = i.clone();
                    std::thread::spawn(move || do_stop(me2, true));
                }
            }
            None => self.pending_cfg = Some(cfg.local_ai.clone()),
        }
    }

    fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}

    /// 守护退出（对齐生产 on_exit 契约 ≤2s）：服务在跑就只 terminate 不等待。
    fn on_exit(&mut self, _reason: &str, _log: &dyn Fn(&str)) {
        if let Some(me) = self.inner.as_ref() {
            let st = me.state();
            if st != St::Idle {
                do_stop(me.clone(), true);
            }
        }
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        // 惰性初始化：EventLog 只能从 env 拿（对齐 shutdown_bin 的做法）
        if self.inner.is_none() {
            let Some(cfg) = self.pending_cfg.take() else { return };
            self.inner = Some(Arc::new(Inner {
                state: Mutex::new(St::Idle),
                child: Mutex::new(None),
                busy: AtomicBool::new(false),
                healthy: AtomicBool::new(false),
                probe_fail: AtomicU32::new(0),
                last_probe: Mutex::new(None),
                error_since: Mutex::new(None),
                idle_since: Mutex::new(None),
                log: env.log.clone(),
                cfg: Mutex::new(cfg),
            }));
        }
        let me = self.inner.as_ref().unwrap();
        let cfg = me.cfg();
        let now = Instant::now();

        if !cfg.enabled {
            if me.state() != St::Idle {
                let me2 = me.clone();
                std::thread::spawn(move || do_stop(me2, true));
            }
            return;
        }

        // 读信号文件（轻量 stat + 小文件读）
        let want = std::fs::read_to_string(&cfg.signal_path)
            .ok()
            .and_then(|t| parse_signal(&t))
            .is_some();

        let state = me.state();

        // 探测节流：只在"可能正在服务"的状态探测（idle 时拉 curl 纯属空转）
        if state == St::Ready || state == St::External {
            let due = {
                let lp = lock_or(&me.last_probe);
                lp.map(|t| now.duration_since(t).as_secs_f64() >= cfg.probe_interval_sec)
                    .unwrap_or(true)
            };
            if due {
                *lock_or(&me.last_probe) = Some(now);
                let me2 = me.clone();
                std::thread::spawn(move || do_probe(me2));
            }
        }

        // St::Error 恢复：信号撤回 或 错误冷却 30s 到期后自动回到 Idle，防止永久卡死
        if state == St::Error {
            let cooled = lock_or(&me.error_since)
                .map(|t| now.duration_since(t).as_secs() >= 30)
                .unwrap_or(true);
            if !want || cooled {
                me.set_state(St::Idle);
                me.log("本地 AI 从错误状态恢复待命");
            }
        }

        // 状态卡死回收 ① external 探不到服务 → 回 idle（v1.0.4 修复）
        if state == St::External && me.probe_fail.load(Ordering::SeqCst) >= EXTERNAL_LOST_STREAK {
            me.set_state(St::Idle);
            me.busy.store(false, Ordering::SeqCst);
            me.probe_fail.store(0, Ordering::SeqCst);
            *lock_or(&me.idle_since) = None;
            write_ready(&cfg, "stopped", &[("external", true.into())]);
            me.log("本地 AI 外部服务已消失，回到待命（下次请求会自己拉起）");
        }
        // ② 自己拉起的服务退了 → 清状态写 stopped，别让 ready.json 悬着 ready
        if state == St::Ready {
            let exited = lock_or(&me.child)
                .as_mut()
                .and_then(|c| c.try_wait().ok())
                .flatten()
                .is_some();
            if exited {
                let code = lock_or(&me.child)
                    .as_mut()
                    .and_then(|c| c.try_wait().ok().flatten())
                    .and_then(|s| s.code())
                    .unwrap_or(-1);
                terminate_own(me, true);
                me.set_state(St::Idle);
                me.busy.store(false, Ordering::SeqCst);
                *lock_or(&me.idle_since) = None;
                write_ready(&cfg, "stopped", &[("exit_code", code.into())]);
                me.log(&format!("本地 AI 服务已自行退出（exit={}），回到待命", code));
            }
        }

        // 请求出现且 idle → 原子抢占 St::Starting 后后台拉起
        if want && me.try_begin_start() {
            let me2 = me.clone();
            std::thread::spawn(move || do_start(me2));
        }

        let state = me.state();
        // 空闲判定：信号消失 + 不繁忙 → 计时；Ready 超时 → 关闭
        let mut idle_since = lock_or(&me.idle_since);
        if want {
            *idle_since = None;
        } else if (state == St::Ready || state == St::External) && !me.busy.load(Ordering::SeqCst) {
            match *idle_since {
                None => *idle_since = Some(now),
                Some(t) => {
                    if state == St::Ready && now.duration_since(t).as_secs() >= cfg.idle_timeout_sec {
                        drop(idle_since);
                        let me2 = me.clone();
                        std::thread::spawn(move || do_stop(me2, false));
                    }
                }
            }
        } else {
            *idle_since = None;
        }
        let _ = env.app_dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wbox_core::config::LocalAiConf;

    #[test]
    fn signal_parse_valid_and_invalid() {
        assert!(parse_signal(r#"{"action":"start","client":"x","pid":1}"#).is_some());
        assert!(parse_signal(r#"{"action":"stop"}"#).is_none());
        assert!(parse_signal("not json").is_none());
        assert!(parse_signal("[]").is_none());
    }

    #[test]
    fn server_args_align_production() {
        let cfg = LocalAiConf::default();
        let a = server_args(&cfg);
        assert!(a.contains(&"-m".to_string()));
        assert!(a.contains(&"127.0.0.1".to_string()));
        // 模型路径紧跟 -m
        let mpos = a.iter().position(|s| s == "-m").unwrap();
        assert_eq!(a[mpos + 1], cfg.model_path);
        // 端口在命令行里
        assert!(a.contains(&cfg.port.to_string()));
    }

    #[test]
    fn external_lost_streak_constant() {
        assert_eq!(EXTERNAL_LOST_STREAK, 3);
    }

    /// R10/P-B4 回归测试：热禁用 local_ai 时 on_config 直接触发 do_stop，将非 Idle 状态安全切回 Idle。
    #[test]
    fn hot_disable_stops_external_state_to_idle() {
        let dir = std::env::temp_dir().join(format!("wbox-localai-dis-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut lcfg = LocalAiConf::default();
        lcfg.enabled = true;
        lcfg.signal_path = dir.join("sig.json").to_string_lossy().into_owned();
        let inner = Arc::new(Inner {
            state: Mutex::new(St::External),
            child: Mutex::new(None),
            busy: AtomicBool::new(false),
            healthy: AtomicBool::new(true),
            probe_fail: AtomicU32::new(0),
            last_probe: Mutex::new(None),
            error_since: Mutex::new(None),
            idle_since: Mutex::new(None),
            log: wbox_core::events::EventLog::new(&dir),
            cfg: Mutex::new(lcfg.clone()),
        });
        let mut plugin = LocalAiPlugin {
            inner: Some(inner.clone()),
            pending_cfg: None,
        };
        let mut cfg = Config::default();
        cfg.local_ai = lcfg;
        cfg.local_ai.enabled = false;
        plugin.on_config(&cfg);
        assert!(!plugin.enabled());
        for _ in 0..30 {
            if inner.state() == St::Idle {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(inner.state(), St::Idle, "热禁用后 External 状态必须切回 Idle");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_state_recovers_when_signal_clears_or_empty_mmproj_omitted() {
        let mut lcfg = LocalAiConf::default();
        lcfg.mmproj_path = "   ".into();
        let a = server_args(&lcfg);
        assert!(!a.iter().any(|s| s == "--mmproj"), "空 mmproj_path 不应追加 --mmproj");

        let dir = std::env::temp_dir().join(format!("wbox-localai-err-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut lcfg = LocalAiConf::default();
        lcfg.enabled = true;
        lcfg.signal_path = dir.join("missing_sig.json").to_string_lossy().into_owned();
        let inner = Arc::new(Inner {
            state: Mutex::new(St::Error),
            child: Mutex::new(None),
            busy: AtomicBool::new(false),
            healthy: AtomicBool::new(false),
            probe_fail: AtomicU32::new(0),
            last_probe: Mutex::new(None),
            error_since: Mutex::new(Some(Instant::now())),
            idle_since: Mutex::new(None),
            log: wbox_core::events::EventLog::new(&dir),
            cfg: Mutex::new(lcfg),
        });
        let mut plugin = LocalAiPlugin {
            inner: Some(inner.clone()),
            pending_cfg: None,
        };
        let log = wbox_core::events::EventLog::new(&dir);
        let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
        let mut env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: false,
            now: Instant::now(),
        };
        plugin.on_tick(&mut env);
        assert_eq!(inner.state(), St::Idle, "信号撤回后 St::Error 必须自动恢复到 Idle");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
