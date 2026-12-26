// 本地 AI 按需启停 v1.0.3：TcpStream 直连探测 + 防重入 + 动态模型 alias + 原子落盘
//
// 请求方写信号文件 {"action":"start",...} → 拉起 llama-server → 轮询 /health 就绪
// → 写 ready.json → 信号消失 + /slots 全空闲持续 idle_timeout_sec → 关闭。
// 安全边界逐条继承：
//   1. 只终止本插件拉起的 PID；外部服务 state=external 永不关闭（只清状态回 idle）
//   2. on_tick 只做轻量 stat/状态判断；进程启动、HTTP 探测、关闭都在后台线程
//   3. HTTP 探测改用 Rust 标准库 TcpStream 直连 127.0.0.1（零 curl.exe 子进程）+ probing 闸门防堆积
//   4. external 连续 3 次探测失败判定服务消失 → 回 idle（v1.0.4 修复的死胡同）

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wbox_core::config::{Config, LocalAiConf};
use wbox_core::host_api::{HostApi, HostChild, HostHandle, NullHost};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};

const EXTERNAL_LOST_STREAK: u32 = 3;
const READY_NAME: &str = "local_ai_ready.json";
const MAX_HTTP_BYTES: usize = 256 * 1024;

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
    pub child: Mutex<Option<Box<dyn HostChild>>>,
    pub busy: AtomicBool,
    pub healthy: AtomicBool,
    pub probing: AtomicBool,
    pub probe_fail: AtomicU32,
    pub last_probe: Mutex<Option<Instant>>,
    pub error_since: Mutex<Option<Instant>>,
    pub idle_since: Mutex<Option<Instant>>,
    pub log: wbox_core::events::EventLog,
    pub cfg: Mutex<LocalAiConf>,
    pub host: HostHandle,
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
        host: Arc::new(NullHost),
    })
}

pub struct LocalAiPlugin {
    inner: Option<Arc<Inner>>,
    pending_cfg: Option<LocalAiConf>,
    host: HostHandle,
}

fn now_f() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn derive_alias(model_path: &str) -> Option<String> {
    let stem = Path::new(model_path.trim())
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(stem.to_string())
}

/// 构造 llama-server 命令行（--alias 从 model_path 文件名自动派生，不再写死单一模型）。
pub fn server_args(cfg: &LocalAiConf) -> Vec<String> {
    let mut args = vec![cfg.exe_path.clone(), "-m".into(), cfg.model_path.clone()];
    if !cfg.mmproj_path.trim().is_empty() {
        args.push("--mmproj".into());
        args.push(cfg.mmproj_path.clone());
    }
    if let Some(alias) = derive_alias(&cfg.model_path) {
        args.push("--alias".into());
        args.push(alias);
    }
    args.extend([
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
    ]);
    args
}

/// 解析信号文件内容。坏文件当无请求（不拉起服务）。
pub fn parse_signal(text: &str) -> Option<serde_json::Value> {
    let obj: serde_json::Value = serde_json::from_str(text).ok()?;
    if obj.get("action")?.as_str()? != "start" {
        return None;
    }
    Some(obj)
}

fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let pos = body.windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&body[..pos]).ok()?.trim();
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(hex_part, 16).ok()?;
        body = &body[pos + 2..];
        if sz == 0 {
            return Some(out);
        }
        if body.len() < sz + 2 {
            return None;
        }
        out.extend_from_slice(&body[..sz]);
        body = &body[sz + 2..];
    }
}

fn parse_http_json(resp: &[u8]) -> Result<serde_json::Value, String> {
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "invalid http response".to_string())?;
    let head = std::str::from_utf8(&resp[..sep]).map_err(|e| e.to_string())?;
    let mut lines = head.lines();
    let status = lines.next().unwrap_or("");
    if !status.contains(" 200 ") {
        return Err(format!("http status: {}", status));
    }
    let chunked = lines.any(|l| {
        let low = l.to_ascii_lowercase();
        low.starts_with("transfer-encoding:") && low.contains("chunked")
    });
    let raw_body = &resp[sep + 4..];
    if chunked {
        let decoded = decode_chunked(raw_body).ok_or_else(|| "bad chunked body".to_string())?;
        serde_json::from_slice(&decoded).map_err(|e| e.to_string())
    } else {
        serde_json::from_slice(raw_body).map_err(|e| e.to_string())
    }
}

/// 标准库 TcpStream 直连本地 HTTP GET（免除每 2 秒起 curl.exe 子进程）
fn http_json(port: u16, path: &str, timeout_sec: u64) -> Result<serde_json::Value, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_secs(timeout_sec.max(1));
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, port
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(4096);
    let _ = stream.take(MAX_HTTP_BYTES as u64).read_to_end(&mut buf);
    parse_http_json(&buf)
}

fn write_ready(
    cfg: &LocalAiConf,
    status: &str,
    extra: &[(&str, serde_json::Value)],
    host: &dyn HostApi,
) {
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
    let _ = host.atomic_write_bytes(&path, obj.to_string().as_bytes());
}

fn health_ok(cfg: &LocalAiConf) -> bool {
    http_json(cfg.port, "/health", 2)
        .ok()
        .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s == "ok"))
        .unwrap_or(false)
}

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

fn do_start(inner: Arc<Inner>) {
    inner.set_state(St::Starting);
    let cfg = inner.cfg();
    if !cfg.enabled {
        inner.set_state(St::Idle);
        return;
    }
    if health_ok(&cfg) {
        write_ready(
            &cfg,
            "ready",
            &[("pid", 0.into()), ("external", true.into())],
            inner.host.as_ref(),
        );
        inner.set_state(St::External);
        inner.log("本地 AI 服务已由外部启动，插件只等待请求、不接管关闭");
        return;
    }
    write_ready(&cfg, "starting", &[], inner.host.as_ref());
    let cold_start = Instant::now();
    let args = server_args(&cfg);
    let spawned = inner.host.command_hidden_detached(&args[0], &args[1..]);
    let child = match spawned {
        Ok(c) => c,
        Err(e) => {
            write_ready(
                &cfg,
                "error",
                &[("error", e.to_string().into())],
                inner.host.as_ref(),
            );
            inner.set_state(St::Error);
            inner.log(&format!("拉起本地 AI 失败：{}", e));
            return;
        }
    };
    let pid = child.id();
    *lock_or(&inner.child) = Some(child);

    let deadline = Instant::now() + Duration::from_secs(cfg.startup_timeout_sec);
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
        std::thread::sleep(Duration::from_secs(1));
    }
    if !inner.cfg().enabled {
        terminate_own(&inner, true);
        inner.set_state(St::Idle);
        return;
    }
    if ok {
        inner.set_state(St::Ready);
        write_ready(
            &cfg,
            "ready",
            &[("pid", pid.into()), ("port", cfg.port.into())],
            inner.host.as_ref(),
        );
        inner.log(&format!(
            "本地 AI 已就绪：pid={}，冷启动 {:.1}s（上下文 {}）",
            pid,
            cold_start.elapsed().as_secs_f64(),
            cfg.ctx_size
        ));
    } else {
        terminate_own(&inner, false);
        inner.set_state(St::Error);
        write_ready(
            &cfg,
            "error",
            &[("error", "startup timeout or process exited".into())],
            inner.host.as_ref(),
        );
        inner.log("本地 AI 启动超时/退出，已终止本次拉起的进程");
    }
}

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
        write_ready(
            &cfg,
            "stopped",
            &[("external", true.into())],
            inner.host.as_ref(),
        );
    } else if st != St::Error {
        let pid = lock_or(&inner.child).as_ref().map(|c| c.id());
        terminate_own(&inner, quick);
        write_ready(&cfg, "stopped", &[], inner.host.as_ref());
        inner.log(&format!(
            "本地 AI 已关闭：pid={}（空闲超时或插件退出）",
            pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
        ));
    } else {
        terminate_own(&inner, true);
        write_ready(&cfg, "stopped", &[], inner.host.as_ref());
    }
    inner.set_state(St::Idle);
    inner.busy.store(false, Ordering::SeqCst);
    *lock_or(&inner.idle_since) = None;
}

struct ProbingGuard<'a>(&'a AtomicBool);
impl Drop for ProbingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn do_probe(inner: Arc<Inner>) {
    let _guard = ProbingGuard(&inner.probing);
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
    fn version(&self) -> &'static str {
        "1.0.3"
    }
    fn enabled(&self) -> bool {
        self.inner
            .as_ref()
            .map(|i| i.cfg().enabled)
            .or_else(|| self.pending_cfg.as_ref().map(|c| c.enabled))
            .unwrap_or(false)
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn on_config(&mut self, cfg: &Config) {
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

    fn on_exit(&mut self, _reason: &str, _log: &dyn Fn(&str)) {
        if let Some(me) = self.inner.as_ref() {
            if me.state() != St::Idle {
                do_stop(me.clone(), true);
            }
        }
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        if self.inner.is_none() {
            let Some(cfg) = self.pending_cfg.take() else {
                return;
            };
            self.inner = Some(Arc::new(Inner {
                state: Mutex::new(St::Idle),
                child: Mutex::new(None),
                busy: AtomicBool::new(false),
                healthy: AtomicBool::new(false),
                probing: AtomicBool::new(false),
                probe_fail: AtomicU32::new(0),
                last_probe: Mutex::new(None),
                error_since: Mutex::new(None),
                idle_since: Mutex::new(None),
                log: env.log.clone(),
                cfg: Mutex::new(cfg),
                host: self.host.clone(),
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

        let want = std::fs::read_to_string(&cfg.signal_path)
            .ok()
            .and_then(|t| parse_signal(&t))
            .is_some();

        let state = me.state();

        if state == St::Ready || state == St::External {
            let due = {
                let lp = lock_or(&me.last_probe);
                lp.map(|t| now.duration_since(t).as_secs_f64() >= cfg.probe_interval_sec)
                    .unwrap_or(true)
            };
            if due && !me.probing.swap(true, Ordering::SeqCst) {
                *lock_or(&me.last_probe) = Some(now);
                let me2 = me.clone();
                std::thread::spawn(move || do_probe(me2));
            }
        }

        if state == St::Error {
            let cooled = lock_or(&me.error_since)
                .map(|t| now.duration_since(t).as_secs() >= 30)
                .unwrap_or(true);
            if !want || cooled {
                me.set_state(St::Idle);
                me.log("本地 AI 从错误状态恢复待命");
            }
        }

        if state == St::External && me.probe_fail.load(Ordering::SeqCst) >= EXTERNAL_LOST_STREAK {
            me.set_state(St::Idle);
            me.busy.store(false, Ordering::SeqCst);
            me.probe_fail.store(0, Ordering::SeqCst);
            *lock_or(&me.idle_since) = None;
            write_ready(
                &cfg,
                "stopped",
                &[("external", true.into())],
                me.host.as_ref(),
            );
            me.log("本地 AI 外部服务已消失，回到待命（下次请求会自己拉起）");
        }

        if state == St::Ready {
            let exited_code = lock_or(&me.child)
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .map(|code| code);
            if let Some(code) = exited_code {
                terminate_own(me, true);
                me.set_state(St::Idle);
                me.busy.store(false, Ordering::SeqCst);
                *lock_or(&me.idle_since) = None;
                write_ready(
                    &cfg,
                    "stopped",
                    &[("exit_code", code.into())],
                    me.host.as_ref(),
                );
                me.log(&format!("本地 AI 服务已自行退出（exit={}），回到待命", code));
            }
        }

        if want && me.try_begin_start() {
            let me2 = me.clone();
            std::thread::spawn(move || do_start(me2));
        }

        let state = me.state();
        let mut idle_since = lock_or(&me.idle_since);
        if want {
            *idle_since = None;
        } else if (state == St::Ready || state == St::External) && !me.busy.load(Ordering::SeqCst) {
            match *idle_since {
                None => *idle_since = Some(now),
                Some(t) => {
                    if state == St::Ready
                        && now.duration_since(t).as_secs() >= cfg.idle_timeout_sec
                    {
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
    use wbox_core::host_api::HostApi;

    struct MockHost {
        writes: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl HostApi for MockHost {
        fn atomic_write_bytes(&self, path: &Path, _data: &[u8]) -> Result<(), String> {
            self.writes.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
    }

    #[test]
    fn signal_parse_valid_and_invalid() {
        assert!(parse_signal(r#"{"action":"start","client":"x","pid":1}"#).is_some());
        assert!(parse_signal(r#"{"action":"stop"}"#).is_none());
        assert!(parse_signal("not json").is_none());
        assert!(parse_signal("[]").is_none());
    }

    #[test]
    fn server_args_derives_dynamic_alias_from_model_path() {
        let mut cfg = LocalAiConf::default();
        cfg.model_path = "D:/models/Llama-3.2-8B-Q4.gguf".into();
        let a = server_args(&cfg);
        let mpos = a.iter().position(|s| s == "-m").unwrap();
        assert_eq!(a[mpos + 1], cfg.model_path);
        let apos = a.iter().position(|s| s == "--alias").unwrap();
        assert_eq!(a[apos + 1], "Llama-3.2-8B-Q4");
        assert!(a.contains(&cfg.port.to_string()));
    }

    #[test]
    fn parse_http_json_supports_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\"}";
        assert_eq!(parse_http_json(plain).unwrap()["status"], "ok");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nf\r\n{\"status\":\"ok\"}\r\n0\r\n\r\n";
        assert_eq!(parse_http_json(chunked).unwrap()["status"], "ok");

        let err503 = b"HTTP/1.1 503 Service Unavailable\r\n\r\n{}";
        assert!(parse_http_json(err503).is_err());
    }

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
            probing: AtomicBool::new(false),
            probe_fail: AtomicU32::new(0),
            last_probe: Mutex::new(None),
            error_since: Mutex::new(None),
            idle_since: Mutex::new(None),
            log: wbox_core::events::EventLog::new(&dir),
            cfg: Mutex::new(lcfg.clone()),
            host: Arc::new(NullHost),
        });
        let mut plugin = LocalAiPlugin {
            inner: Some(inner.clone()),
            pending_cfg: None,
            host: Arc::new(NullHost),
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
    fn write_ready_uses_injected_host_callback() {
        let dir = std::env::temp_dir().join(format!("wbox-localai-host-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut cfg = LocalAiConf::default();
        cfg.signal_path = dir.join("sig.json").to_string_lossy().into_owned();
        let mock = MockHost {
            writes: std::sync::Mutex::new(Vec::new()),
        };
        write_ready(&cfg, "ready", &[("pid", 1.into())], &mock);
        assert_eq!(
            *mock.writes.lock().unwrap(),
            vec![dir.join(READY_NAME)],
            "ready 状态落盘必须经 HostApi 回调"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_state_recovers_when_signal_clears_or_empty_mmproj_omitted() {
        let mut lcfg = LocalAiConf::default();
        lcfg.mmproj_path = "   ".into();
        let a = server_args(&lcfg);
        assert!(
            !a.iter().any(|s| s == "--mmproj"),
            "空 mmproj_path 不应追加 --mmproj"
        );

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
            probing: AtomicBool::new(false),
            probe_fail: AtomicU32::new(0),
            last_probe: Mutex::new(None),
            error_since: Mutex::new(Some(Instant::now())),
            idle_since: Mutex::new(None),
            log: wbox_core::events::EventLog::new(&dir),
            cfg: Mutex::new(lcfg),
            host: Arc::new(NullHost),
        });
        let mut plugin = LocalAiPlugin {
            inner: Some(inner.clone()),
            pending_cfg: None,
            host: Arc::new(NullHost),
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
