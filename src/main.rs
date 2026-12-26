// wbox-rs 实验版入口：selfcheck（无界面自检） / events（WMI 订阅冒烟） / run（守护） / gui（面板）
// release 隐藏控制台窗口：GUI 面板不该带黑框，对齐生产版双击即开面板
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod guardctl;
// 面板共享层（注册表/皮肤/皮肤包/配置存取）：两套 GUI 共用，v0.8.2 提为顶层
mod registry;
mod skin;
mod skinpack;
mod store;
// CPUI 面板（纯 CPU 渲染）
mod gui_cpui;
mod pipe;
mod platform;
mod plugins_loader;
mod plugin_sign;
mod single;
mod tray;

use wbox_core::ace;
use wbox_core::config;
use wbox_core::config_schema;
use wbox_core::events;
use wbox_core::gates;
use wbox_core::game_lib;
use wbox_core::procs;
use wbox_core::throttle;
use wbox_core::wmi_events;
use wbox_core::plugin::{SessionEvent, TickEnv};

use std::process::ExitCode;
use std::time::{Duration, Instant};

/// P10/v0.9.14：读 idle_shutdown 关机失败告警（shutdown_alert.tmp）。
/// 1 小时内有效 → (degraded=true, 累计失败次数)；读不到/过期/损坏 = 无告警。
/// 不改 Plugin trait（跨 DLL vtable 冻结，见 §13.4/§15），走文件侧通道点亮面板红点。
fn read_shutdown_alert(path: &std::path::Path) -> (bool, u64) {
    let Ok(text) = std::fs::read_to_string(path) else { return (false, 0) };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return (false, 0) };
    let ts = v["ts"].as_u64().unwrap_or(0);
    let count = v["count"].as_u64().unwrap_or(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if now.saturating_sub(ts) < 3600 { (true, count.max(1)) } else { (false, 0) }
}

/// SystemTime 秒 → UTC ISO-8601（config_issues.json 的 checked_at，避免引入日期库）
fn iso_utc(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 { y += 1; }
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// P21/C2: 插件 DLL 在重载/退出时故意不 FreeLibrary（P20 dump 归因），因此模块
/// 只增不减。把加载轮次、保活句柄数与进程模块数写进日志，作为已知取舍的
/// 可观测口径：连续热重载后进程模块数应能由 loads 和插件 cache 路径解释。
fn plugin_module_budget() -> (usize, usize) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    unsafe {
        let mut snap = None;
        for _ in 0..3 {
            match CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, GetCurrentProcessId()) {
                Ok(h) => {
                    snap = Some(h);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        let snap = match snap {
            Some(h) => h,
            None => return (0, 0),
        };
        let mut total = 0usize;
        let mut plugin = 0usize;
        let mut e = MODULEENTRY32W::default();
        e.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        if Module32FirstW(snap, &mut e).is_ok() {
            loop {
                total += 1;
                let len = e.szExePath.iter().position(|&c| c == 0).unwrap_or(0);
                let path = String::from_utf16_lossy(&e.szExePath[..len]).to_lowercase();
                if path.contains("\\plugins\\cache\\") {
                    plugin += 1;
                }
                if Module32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        (total, plugin)
    }
}

/// 配置校验结果：日志去重 + 落盘 config_issues.json（对齐生产 _note_config_issues）。
fn note_config_issues(
    app_dir: &std::path::Path,
    issues: &[config_schema::Issue],
    log: &events::EventLog,
    sig: &mut String,
) {
    let new_sig = config_schema::signature(issues);
    if new_sig == *sig { return; }
    *sig = new_sig;
    let path = app_dir.join("config_issues.json");
    if issues.is_empty() {
        let _ = std::fs::remove_file(&path);
        log.write("config", "配置校验：所有字段有效");
        return;
    }
    log.write(
        "config",
        &format!(
            "配置校验发现 {} 处问题，已按采用值继续运行：{}",
            issues.len(),
            config_schema::describe(issues, 6)
        ),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "checked_at": iso_utc(now),
        "items": issues
    });
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(&path, text);
    }
}

/// 守护侧命名管道命令上下文（入口与面板通过命令交互的共享状态）。
struct DaemonCtx {
    app_dir: std::path::PathBuf,
    cfg_path: std::path::PathBuf,
    config_refresh: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

fn set_config_path(root: &mut serde_json::Value, path: &[String], value: serde_json::Value) {
    if !root.is_object() {
        *root = serde_json::Value::Object(serde_json::Map::new());
    }
    let mut cur = root;
    let last = path.len().saturating_sub(1);
    for (i, key) in path.iter().enumerate() {
        if i == last {
            if let Some(map) = cur.as_object_mut() {
                map.insert(key.clone(), value);
            }
            return;
        }
        if !cur.is_object() {
            *cur = serde_json::Value::Object(serde_json::Map::new());
        }
        let map = cur.as_object_mut().unwrap();
        let entry = map
            .entry(key.clone())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(serde_json::Map::new());
        }
        cur = entry;
    }
}

fn parse_patch_items(
    req: &serde_json::Value,
) -> Result<Vec<(Vec<String>, serde_json::Value)>, String> {
    let arr = req
        .get("items")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "config_patch 缺少 items 数组".to_string())?;
    let mut items = Vec::with_capacity(arr.len());
    for item in arr {
        let path = item
            .get("path")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "config_patch item 缺少 path 数组".to_string())?;
        let mut segs = Vec::with_capacity(path.len());
        for seg in path {
            let s = seg
                .as_str()
                .ok_or_else(|| "config_patch path 元素必须是字符串".to_string())?;
            if s.is_empty() || s.contains('\0') {
                return Err("config_patch path 含非法键".into());
            }
            segs.push(s.to_string());
        }
        if segs.is_empty() {
            return Err("config_patch path 不能为空".into());
        }
        let value = item
            .get("value")
            .cloned()
            .ok_or_else(|| "config_patch item 缺少 value".to_string())?;
        items.push((segs, value));
    }
    Ok(items)
}

fn read_config_for_command(path: &std::path::Path) -> Result<serde_json::Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let v: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| format!("config.json 解析失败: {}", e))?;
            if !v.is_object() {
                return Err("config.json 顶层不是 JSON 对象".into());
            }
            Ok(v)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(serde_json::Value::Object(serde_json::Map::new()))
        }
        Err(e) => Err(format!("读取 config.json 失败: {}", e)),
    }
}

/// 守护侧核心配置补丁：保留未知键 → 按 config_schema 校验修正 → 原子落盘。
fn apply_config_patch(
    path: &std::path::Path,
    items: &[(Vec<String>, serde_json::Value)],
) -> Result<(serde_json::Value, Vec<config_schema::Issue>), String> {
    let mut root = read_config_for_command(path)?;
    for (key_path, value) in items {
        set_config_path(&mut root, key_path, value.clone());
    }
    let defaults = config::Config::production_defaults();
    let issues = config_schema::validate(&mut root, &defaults);
    let text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    wbox_core::win_util::atomic_write_bytes(path, text.as_bytes())?;
    Ok((root, issues))
}

fn handle_config_get(
    path: &std::path::Path,
) -> Result<(serde_json::Value, Vec<config_schema::Issue>), String> {
    let mut root = read_config_for_command(path)?;
    let defaults = config::Config::production_defaults();
    let issues = config_schema::validate(&mut root, &defaults);
    Ok((root, issues))
}

fn lookup_json_path<'a>(v: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = v;
    for key in path.split('.') {
        cur = cur.get(key)?;
    }
    Some(cur)
}

/// 守护侧按生产键/嵌套键/Config::production_defaults 同一口径判定插件启用状态。
fn plugin_enabled_in_config(
    cfg_raw: &serde_json::Value,
    toggle: &[String],
    defaults: &serde_json::Value,
) -> bool {
    toggle.iter().any(|k| {
        if let Some(v) = lookup_json_path(cfg_raw, k).and_then(|x| x.as_bool()) {
            return v;
        }
        if let Some(prefix) = k.strip_suffix("_enabled") {
            let nested = format!("{}.enabled", prefix);
            if let Some(v) = lookup_json_path(cfg_raw, &nested).and_then(|x| x.as_bool()) {
                return v;
            }
        }
        lookup_json_path(defaults, k)
            .and_then(|x| x.as_bool())
            .unwrap_or(false)
    })
}

/// 守护侧构造面板插件清单元数据（manifest 发现、默认值补全、enabled 判定均在此统一完成）。
fn build_plugin_metadata(
    app_dir: &std::path::Path,
    cfg_path: &std::path::Path,
) -> Result<Vec<registry::PluginMeta>, String> {
    let manifests = plugins_loader::manifests(app_dir);
    let defaults = config::Config::production_defaults();
    let mut metas = registry::parse_manifests(&manifests, &defaults);
    let cfg_raw: serde_json::Value = std::fs::read_to_string(cfg_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    for meta in &mut metas {
        meta.enabled = plugin_enabled_in_config(&cfg_raw, &meta.toggle, &defaults);
    }
    Ok(metas)
}

fn dispatch_daemon_json(
    ctx: &DaemonCtx,
    req: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let cmd = req
        .get("cmd")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "请求缺少 cmd 字段".to_string())?;
    match cmd {
        "config_get" => {
            let (config, issues) = handle_config_get(&ctx.cfg_path)?;
            Ok(serde_json::json!({"ok": true, "config": config, "issues": issues}))
        }
        "config_patch" => {
            let items = parse_patch_items(req)?;
            let (config, issues) = apply_config_patch(&ctx.cfg_path, &items)?;
            ctx.config_refresh
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!({"ok": true, "config": config, "issues": issues}))
        }
        "guard_task_state" => {
            let (exists, autostart) = guardctl::query_task_state()?;
            Ok(serde_json::json!({"ok": true, "exists": exists, "autostart": autostart}))
        }
        "guard_autostart_set" => {
            let enabled = req
                .get("enabled")
                .and_then(|x| x.as_bool())
                .ok_or_else(|| "guard_autostart_set 缺少 enabled 布尔值".to_string())?;
            guardctl::set_autostart(enabled)?;
            Ok(serde_json::json!({"ok": true, "enabled": enabled}))
        }
        "guard_stop" => {
            guardctl::stop_guard(&ctx.app_dir)?;
            Ok(serde_json::json!({"ok": true}))
        }
        "diag_export" => {
            let path = guardctl::bundle_diag(&ctx.app_dir)?;
            Ok(serde_json::json!({"ok": true, "path": path}))
        }
        "plugin_list" => {
            let plugins = build_plugin_metadata(&ctx.app_dir, &ctx.cfg_path)?;
            Ok(serde_json::json!({"ok": true, "plugins": plugins}))
        }
        "plugin_confirm" => {
            let zip = req
                .get("zip")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "plugin_confirm 缺少 zip 路径".to_string())?;
            let body = plugins_loader::plugin_confirm_text(std::path::Path::new(zip))?;
            Ok(serde_json::json!({"ok": true, "body": body}))
        }
        "plugin_install" => {
            let zip = req
                .get("zip")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "plugin_install 缺少 zip 路径".to_string())?;
            let message = plugins_loader::install_zip(&ctx.app_dir, std::path::Path::new(zip))?;
            Ok(serde_json::json!({"ok": true, "message": message}))
        }
        "plugin_uninstall" => {
            let id = req
                .get("id")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "plugin_uninstall 缺少 id".to_string())?;
            let message = plugins_loader::uninstall_plugin(&ctx.app_dir, id)?;
            Ok(serde_json::json!({"ok": true, "message": message}))
        }
        other => Err(format!("未知命令: {}", other)),
    }
}

fn main() -> ExitCode {
    let _crash_hook_previous =
        install_crash_hook(std::env::current_dir().unwrap_or_default());
    let arg = std::env::args().nth(1).unwrap_or_else(|| "selfcheck".into());
    let r = match arg.as_str() {
        "selfcheck" => cmd_selfcheck(),
        "events" => cmd_events(),
        "diag" => cmd_diag(),
        "run" => cmd_run(),
        "gui" => cmd_gui(),
        "plugins" => cmd_plugins(),
        "plugin" => {
            let id = std::env::args().nth(2).unwrap_or_default();
            cmd_plugin(&id)
        }
        "plugin-install" => {
            let zip = std::env::args().nth(2).unwrap_or_default();
            cmd_plugin_install(&zip)
        }
        other => Err(format!(
            "未知子命令: {}（selfcheck / events / diag / run / gui / plugins / plugin <id> / plugin-install <zip>）",
            other
        )),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[wbox-rs] {}", e);
            ExitCode::FAILURE
        }
    }
}

type CrashHook = std::sync::Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// C19：写 crash-<本地时间戳>.log；返回旧 hook，测试可在 catch_unwind 后恢复。
fn install_crash_hook(dir: std::path::PathBuf) -> CrashHook {
    let previous: CrashHook = std::sync::Arc::from(std::panic::take_hook());
    let prev = std::sync::Arc::clone(&previous);
    std::panic::set_hook(Box::new(move |info| {
        write_crash_report(&dir, info);
        prev(info);
    }));
    previous
}

fn write_crash_report(dir: &std::path::Path, info: &std::panic::PanicHookInfo<'_>) {
    use std::fmt::Write as _;
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let human = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_string());
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>").to_string();
    let backtrace = std::backtrace::Backtrace::force_capture();
    let mut text = String::new();
    let _ = writeln!(text, "time: {}", human);
    let _ = writeln!(text, "version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(text, "thread: {} ({:?})", thread_name, thread.id());
    let _ = writeln!(text, "location: {}", location);
    let _ = writeln!(text, "message: {}", message);
    let _ = writeln!(text, "backtrace:\n{}", backtrace);
    let path = dir.join(format!("crash-{}.log", stamp));
    let _ = std::fs::write(path, text);
}

/// C14：GUI 单实例。互斥量沿用 `wbox-rs-single-instance` 命名空间，
/// 用 `-gui` 后缀与守护进程的实例 key 隔离；第二个 GUI 只负责激活已有窗口。
fn cmd_gui() -> Result<(), String> {
    match single::acquire_keyed("gui") {
        Ok(_gui_mutex) => gui_cpui::run(),
        Err(_) => {
            let found = single::signal_gui_activate() || activate_existing_gui();
            let log = events::EventLog::new(&std::env::current_dir().unwrap_or_default());
            if found {
                log.write("gui", "gui single-instance activate");
            } else {
                log.write("gui", "gui single-instance activate (window not found)");
            }
            Ok(())
        }
    }
}

/// 找主窗口并恢复/前置。启动瞬间第一个 GUI 可能还没建窗，最多等 1 秒。
fn activate_existing_gui() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, SetForegroundWindow, ShowWindow, SwitchToThisWindow,
        SW_RESTORE,
    };
    for attempt in 0..20 {
        if let Ok(hwnd) =
            unsafe { FindWindowW(None, windows::core::w!("WBOX 测试版")) }
        {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                SwitchToThisWindow(hwnd, true);
            }
            return true;
        }
        if attempt < 19 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    false
}

fn cmd_selfcheck() -> Result<(), String> {
    println!("== wbox-rs v{} 自检 ==", env!("CARGO_PKG_VERSION"));

    // 1. 配置
    let cfg_path = std::path::Path::new("config.json");
    let cfg = config::Config::load(cfg_path).unwrap_or_default();
    println!(
        "[config] grace={}s exit_grace={}s ace_age={}s quiet={}s cooldown={}s tick={}s watch={:?}",
        cfg.grace_sec, cfg.exit_grace_sec, cfg.ace_age_sec, cfg.quiet_sec, cfg.cooldown_sec,
        cfg.tick_sec, cfg.watch_exes
    );

    // 2. 进程快照
    let snap = procs::ProcSnapshot::take();
    println!(
        "[procs] {} 个进程；样例: {:?}",
        snap.entries.len(),
        snap.sample(5)
    );

    // 3. 闸门判定（两组标准输入走一遍）
    for (tag, phase, grace, blocker, ace, quiet, cd) in [
        ("空闲全过", gates::Phase::Idle, None, false, Some(400), Some(40), 0),
        ("会话中", gates::Phase::Active, None, true, Some(400), Some(40), 0),
        ("grace 中", gates::Phase::Grace, Some(120), false, Some(400), Some(40), 0),
        ("ACE 年轻", gates::Phase::Idle, None, false, Some(120), Some(40), 0),
    ] {
        let input = gates::GateInput {
            phase,
            grace_left_sec: grace,
            blocker_running: blocker,
            ace_age_sec: ace,
            quiet_sec: quiet,
            cooldown_left_sec: cd,
        };
        println!("[gates] {} -> {:?}", tag, gates::evaluate(&input));
    }

    // 4. ACE 服务状态（无管理员权限时输出原因，不 panic）
    for (name, st) in ace::query_all() {
        println!("[ace] {} -> {:?}", name, st);
    }

    // 5. 原生 zip 插件清单检查（P4/C39：已移除废弃的 rhai 脚本演示引擎）
    let plugins_found = registry::load(&std::env::current_dir().unwrap_or_default());
    println!("[plugin] 原生 zip 插件清单发现 {} 个", plugins_found.len());

    // 6. WMI 订阅冒烟。C25：单项外框超时 <=3s；WMI 在受限环境会卡在
    // connect/notification，不能拖死后面的 [diag]/exit 行。
    let wmi_probe = run_probe_with_timeout(Duration::from_millis(3000), || {
        let mut events: Vec<(u32, String)> = Vec::new();
        let result = wmi_events::run_for(Duration::from_secs(2), |t| {
            events.push((t.process_id, t.process_name.clone()));
        });
        (result, events)
    });
    match wmi_probe {
        Some((Ok(n), events)) => {
            for (pid, name) in events {
                println!("[wmi] start pid={} name={}", pid, name);
            }
            println!("[wmi] 2s 收到 {} 条进程启动事件", n);
        }
        Some((Err(e), _)) => println!("[wmi] 订阅失败（回落轮询）: {}", e),
        None => println!("[wmi] 超时（>3s），降级跳过（不阻塞后续自检）"),
    }

    // 7. 心跳管道自连测试：使用进程隔离自检管道名（R9/B6），避免与正在运行的守护管道冲突
    let selfcheck_pipe = format!(r"\\.\pipe\wbox-rs-selfcheck-{}", std::process::id());
    pipe::serve_forever(&selfcheck_pipe, |_| {}, || "{}".to_string());
    std::thread::sleep(Duration::from_millis(120));
    match pipe::client_ping(&selfcheck_pipe, "ping") {
        Ok(reply) => println!("[pipe] ping -> {}", reply),
        Err(e) => println!("[pipe] 自连失败: {}", e),
    }

    // 8. 限速（对自身进程，无害）
    match throttle::apply_idle_throttle() {
        Ok(()) => println!("[throttle] IDLE 优先级 + IoPriority=0 已应用"),
        Err(e) => println!("[throttle] 失败: {}", e),
    }

    // 9. zip 插件（治理状态）
    let app_dir = std::env::current_dir().unwrap_or_default();
    let log = events::EventLog::new(&app_dir);
    let loaded = plugins_loader::load_all(&app_dir, &log);
    let _libs = loaded.libs;
    let mut host = loaded.host;
    host.dispatch_config(&cfg);
    println!(
        "[plugins] {:?} 健康={:?}（enabled 以 config 为准）",
        host.ids(),
        host.health()
    );
    let crash_files = std::fs::read_dir(&app_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("crash-") && n.ends_with(".log"))
                .count()
        })
        .unwrap_or(0);
    println!("[diag] crash_files={}", crash_files);

    println!("== 自检完成 ==");
    println!("exit=0");
    Ok(())
}

/// C25：给可能卡死的 WMI 单项探测套一个硬外框。探测线程失联时主线程
/// 立刻返回 None（调用方降级 skip），不等待后台线程；进程退出时线程随进程结束。
fn run_probe_with_timeout<T: Send + 'static>(
    timeout: Duration,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(probe());
    });
    rx.recv_timeout(timeout).ok()
}

fn cmd_events() -> Result<(), String> {
    println!("订阅 Win32_ProcessStartTrace 6 秒…");
    let n = wmi_events::run_for(Duration::from_secs(6), |t| {
        println!("  start pid={} name={}", t.process_id, t.process_name);
    })?;
    println!("共 {} 条事件", n);
    Ok(())
}

/// C20：生成诊断包并输出 zip 路径（复用 guardctl::bundle_diag）。
fn cmd_diag() -> Result<(), String> {
    let app_dir = std::env::current_dir().unwrap_or_default();
    let path = guardctl::bundle_diag(&app_dir)?;
    println!("{}", path);
    Ok(())
}

/// 安装 zip 插件包（拷入 plugins/ 并解压验证；写热重载标记，守护空闲时自动生效）
fn cmd_plugin_install(zip: &str) -> Result<(), String> {
    if zip.is_empty() {
        return Err("用法: wbox-rs plugin-install <zip 路径>".into());
    }
    let app_dir = std::env::current_dir().unwrap_or_default();
    let msg = plugins_loader::install_zip(&app_dir, std::path::Path::new(zip))?;
    println!("[plugin-install] {}", msg);
    Ok(())
}

/// 列出插件
fn cmd_plugins() -> Result<(), String> {
    let app_dir = std::env::current_dir().unwrap_or_default();
    let log = events::EventLog::new(&app_dir);
    let loaded = plugins_loader::load_all(&app_dir, &log);
    let _libs = loaded.libs;
    let host = loaded.host;
    println!("已安装插件: {:?}", host.ids());
    println!("真机单插件实验: wbox-rs plugin <id>（会话判定同 run，无托盘/管道，Ctrl+C 退出）");
    Ok(())
}

/// 真机插件实验：headless 循环只跑指定插件（逗号分隔多个），5s 一轮，状态变化直接打印到控制台
fn cmd_plugin(ids_arg: &str) -> Result<(), String> {
    if ids_arg.is_empty() {
        return Err("用法: wbox-rs plugin <id[,id2,...]>".into());
    }
    let ids: Vec<String> = ids_arg
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if ids.is_empty() {
        return Err("用法: wbox-rs plugin <id[,id2,...]>".into());
    }
    let cfg_path = std::path::Path::new("config.json");
    let mut cfg = config::Config::load(cfg_path).unwrap_or_default();
    let app_dir = std::env::current_dir().unwrap_or_default();
    let log = events::EventLog::new(&app_dir);

    let loaded = plugins_loader::load_all(&app_dir, &log);
    let _libs = loaded.libs;
    let mut host = loaded.host;
    for id in &ids {
        if host.get(id).is_none() {
            return Err(format!("未知插件 {}，可用: {:?}", id, host.ids()));
        }
    }
    println!("[plugin-run] 启用 {:?}，5s 一轮，Ctrl+C 退出", ids);
    log.write("plugin-run", &format!("start {}", ids.join(",")));
    // v0.7.15：实验入口同样合并游戏库名单（与守护判定口径一致）
    let lib = game_lib::Watcher::start(&cfg, app_dir.clone(), log.clone());

    let mut session_started = false;
    let mut tick: u64 = 0;
    let mut sys = procs::new_system();
    loop {
        if cfg.reload_if_changed(cfg_path) {
            log.reload_limit(cfg_path);
        }
        tick += 1;
        let snapshot = match sys.as_mut() {
            Some(s) => procs::ProcSnapshot::take_with(s),
            None => procs::ProcSnapshot::take(),
        };
        let active = game_lib::game_watch_hit(&cfg, &lib.names(), &snapshot);        let mut env = TickEnv {
            snapshot: &snapshot,
            log: &log,
            app_dir: &app_dir,
            session_active: active,
            now: Instant::now(),
        };
        // 会话迁移事件先触发（对齐生产 on_session_start/end 语义），再逐插件 tick
        let mut transition: Option<SessionEvent> = None;
        if active && !session_started {
            println!("[session] START");
            log.write("session", "start");
            transition = Some(SessionEvent::Start);
            session_started = true;
        } else if !active && session_started {
            println!("[session] END");
            log.write("session", "end");
            transition = Some(SessionEvent::End);
            session_started = false;
        }
        for id in &ids {
            if let Some(p) = host.get(id) {
                // 实验入口同样隔离第三方钩子 panic，避免调试/真机实验进程被带走。
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_config(&cfg))).is_err() {
                    eprintln!("[plugin-run] {} on_config panic，已隔离", id);
                }
                if let Some(ev) = transition {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_session(ev, &mut env))).is_err() {
                        eprintln!("[plugin-run] {} on_session panic，已隔离", id);
                    }
                }
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.on_tick(&mut env))).is_err() {
                    eprintln!("[plugin-run] {} on_tick panic，已隔离", id);
                }
            }
        }
        if tick % 12 == 0 {
            println!(
                "[tick {}] snapshot={} games={:?} active={}",
                tick,
                snapshot.entries.len(),
                cfg.watch_exes.iter().map(|w| snapshot.count_by_name(w)).collect::<Vec<_>>(),
                active
            );
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// 守护主循环（v0.7.10 对齐生产的节拍与语义）：
/// ① 500ms 短轮询只做配置热加载与托盘消息（<0.1% CPU）
/// ② 插件 tick 走双速节拍：事件通道健康时空闲 2s×15=30s、会话 0.4s×5=2s；
///    事件不健康回落 2s / 0.4s；弹窗监视期强制 0.4s（漏窗代价高于 CPU）
/// ③ 会话状态机 idle→active→grace→idle，宽限期内闪断重进恢复为 active
/// ④ 闸门输入接真实 blocker / quiet / cooldown（此前硬编码 false/None/0）
fn cmd_run() -> Result<(), String> {
    let cfg_path = std::path::Path::new("config.json");
    // 启动即按 schema 校验：坏类型/越界值能被修正的修正，修不了的回落默认，
    // 问题写 config_issues.json；校验失败绝不阻止守护启动。
    let (mut cfg, cfg_issues, cfg_load_err) = match config::Config::load_checked(cfg_path) {
        Ok((c, i)) => (c, i, None),
        Err(e) => (config::Config::default(), Vec::new(), Some(e)),
    };
    // instance_key 不进 Config 结构体（v0.9.12 教训：Config 布局是插件 ABI 的
    // 隐式契约，插件 DLL 按编译期偏移读字段；结构体加字段 = 老 DLL 读垃圾，
    // 分配崩）。只从原始 JSON 解析：非空时互斥量名加后缀，沙箱实例与
    // 常驻实例互不排斥。
    let inst_key: String = std::fs::read_to_string(cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("instance_key").and_then(|x| x.as_str()).map(String::from))
        .unwrap_or_default();
    let mutex = single::acquire_keyed(&inst_key)?;
    let _ = &mutex; // 保活

    let app_dir_run = std::env::current_dir().unwrap_or_default();
    // guard.pid（v0.9.12）：安装器 RealTask::stop 的存活判据；
    // 优雅退出时删除，崩溃残留由 stop 侧 process_alive 兜底
    let pid_path = app_dir_run.join("guard.pid");
    let _ = std::fs::write(&pid_path, std::process::id().to_string());
    let log = events::EventLog::new(&app_dir_run);
    log.write("start", &format!("wbox-rs v{}", env!("CARGO_PKG_VERSION")));
    let mut cfg_issue_sig = String::new();
    if let Some(e) = &cfg_load_err {
        log.write("config", &format!("配置读取/解析失败，先按内核默认值运行: {}", e));
    }
    note_config_issues(&app_dir_run, &cfg_issues, &log, &mut cfg_issue_sig);
    // P12-3 启动分级埋点（v0.9.14 起生效）：早段每过一关落一行 stage 日志。
    // 0xC0000374 死亡窗口在早段初始化（§22.5：插件未载）；崩溃后 guard_rs.log
    // 最后一条 stage 即死亡步骤，与 dump（target\p12-dumptool\minidump_probe.py
    // 的模块+偏移）互相印证。纯日志，零行为变更。
    let t_boot = std::time::Instant::now();
    let stage = |n: u8, name: &str, t0: std::time::Instant, log: &events::EventLog| {
        log.write("startup", &format!("stage={} {} ok dt={}ms", n, name, t0.elapsed().as_millis()));
    };
    stage(1, "config+mutex+pidfile", t_boot, &log);

    let log_beat = log.clone();
    // 运行时快照（设置页「进程事件 / 插件健康」经 status 请求读取）
    let wmi_health = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // (启用, 总数, degraded, 累计错误)
    let plugin_health = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize, 0usize, 0u64)));
    // 命名管道配置补丁落盘后置位：主循环下一拍无条件重读 config.json 并热分发
    let config_refresh = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // P10/v0.9.14：idle_shutdown 关机失败告警文件（插件落盘；*.tmp 不进观察窗文件数判据）
    let shutdown_alert_path = app_dir_run.join("shutdown_alert.tmp");
    {
        let wmi = std::sync::Arc::clone(&wmi_health);
        let counts = std::sync::Arc::clone(&plugin_health);
        let alert_path = shutdown_alert_path.clone();
        let status_reply = move || {
                let (on, total, degraded, errors) =
                    *counts.lock().unwrap_or_else(|e| e.into_inner());
                let (alert_on, alert_errors) = read_shutdown_alert(&alert_path);
                serde_json::json!({
                    "wmi": wmi.load(std::sync::atomic::Ordering::SeqCst),
                    "on": on,
                    "total": total,
                    "degraded": degraded != 0 || alert_on,
                    "errors": errors + alert_errors,
                })
                .to_string()
            };
        let ctx = DaemonCtx {
            app_dir: app_dir_run.clone(),
            cfg_path: cfg_path.to_path_buf(),
            config_refresh: std::sync::Arc::clone(&config_refresh),
        };
        pipe::serve_forever_with(
            &cfg.pipe_name,
            move |text| {
                let trimmed = text.trim();
                if trimmed != "status" && trimmed != "ping" && !trimmed.starts_with('{') {
                    let safe = pipe::sanitize_log_text(text);
                    log_beat.write("beat", &format!("beat: {}", safe));
                }
            },
            move |text| {
                let trimmed = text.trim();
                if trimmed == "ping" {
                    return "pong".to_string();
                }
                if trimmed == "status" {
                    return status_reply();
                }
                if trimmed.starts_with('{') {
                    let resp = match serde_json::from_str::<serde_json::Value>(trimmed) {
                        Ok(v) => match dispatch_daemon_json(&ctx, &v) {
                            Ok(r) => r,
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        },
                        Err(e) => {
                            serde_json::json!({"ok": false, "error": format!("请求 JSON 解析失败: {}", e)})
                        }
                    };
                    return resp.to_string();
                }
                "pong".to_string()
            },
        );
    stage(2, "pipe-serve-spawned", t_boot, &log);
    }

    // WMI 唤醒器：Start/Stop 双订阅，命中 watch 名单只置唤醒标志（铁律 9：事件只做唤醒器）
    // v0.7.15：游戏库扫描后台启动，库名单与 watch_exes 合并判定会话
    let lib = game_lib::Watcher::start(&cfg, app_dir_run.clone(), log.clone());
    stage(3, "game-lib-watcher", t_boot, &log);
    let watch_filter = std::sync::Arc::new(std::sync::RwLock::new((
        cfg.watch_exes.clone(),
        cfg.exclude_processes.clone(),
    )));
    let wake = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let log_wake = log.clone();
    let lib_wmi = lib.clone();
    let watch_wmi = std::sync::Arc::clone(&watch_filter);
    // P14-2/P14-3: wmi_events stage hook (source-line tagged, goes to same
    // guard_rs.log). --no-wmi is an EXPERIMENT ONLY switch for the cold-start
    // matrix G5 group; default is unchanged (WMI enabled).
    let log_stage = log.clone();
    let wmi_stage = move |s: &str| log_stage.write("startup", s);
    let no_wmi = std::env::args().any(|a| a == "--no-wmi");
    if no_wmi {
        wmi_stage("4x-wmi-DISABLED-by-flag (experiment only)");
        wmi_health.store(false, std::sync::atomic::Ordering::SeqCst);
    } else {
        wmi_events::watch_forever(
            move |n| {
                let lib_names = lib_wmi.names();
                let g = watch_wmi.read().unwrap_or_else(|e| e.into_inner());
                game_lib::is_watched_process(&g.0, &g.1, &lib_names, n)
            },
            std::sync::Arc::clone(&wake),
            std::sync::Arc::clone(&wmi_health),
            move |detail| log_wake.write("wake", detail),
            wmi_stage,
        );
    }
    stage(4, "wmi-watch-spawned", t_boot, &log);

    // SeDebugPrivilege（对齐生产 enable_debug_privilege）：ACE 限速需要它，
    // 否则改优先级会被拒；普通用户模式申请失败不致命，只记日志。
    let log_priv = log.clone();
    let priv_stage = |s: &str| log_priv.write("startup", s);
    match throttle::enable_debug_privilege_staged(&priv_stage) {
        Ok(true) => log.write("priv", "SeDebugPrivilege: 已启用"),
        Ok(false) => log.write("priv", "SeDebugPrivilege: 不可用（限速/清理可能被拒）"),
        Err(e) => log.write("priv", &format!("SeDebugPrivilege: 申请失败: {}", e)),
    }
    stage(5, "debug-privilege", t_boot, &log);

    // 上次的停止标记（对齐生产 run 入口）：防止新实例秒退
    let stop_flag = app_dir_run.join("stop.flag");
    let reload_flag = app_dir_run.join("plugins_reload.flag");
    if stop_flag.exists() {
        let _ = std::fs::remove_file(&stop_flag);
    }
    // 启动时已经按当前 plugins/ 加载了宿主，残留的 reload 标记不再有意义
    if reload_flag.exists() {
        let _ = std::fs::remove_file(&reload_flag);
    }

    // 托盘：按 icon_style 取 icon-test/icon-light 的 16×16 帧（C23）
    let mut tray = tray::build(cfg_path).map_err(|e| format!("托盘构建失败: {}", e))?; // 持有保活，勿丢
    stage(6, "tray-built", t_boot, &log);
    // 启动后清一遍通知区残影（对齐生产 tray_clean.nudge_async 0.4s 延迟）
    {
        let lg = log.clone();
        tray::nudge_async_startup(move |msg| lg.write("tray", &msg));
    }

    let loaded = plugins_loader::load_all(&app_dir_run, &log);
    stage(7, "plugins-loaded", t_boot, &log);
    let mut libs = loaded.libs; // 进程生命周期内保活（不 FreeLibrary）
    let mut host = loaded.host;
    let mut load_rounds: usize = 1;
    {
        let (pm_total, pm_plugin) = plugin_module_budget();
        log.write(
            "plugin",
            &format!(
                "插件模块保活 loads={} lib_handles={} process_modules={} plugin_modules={}",
                load_rounds,
                libs.len(),
                pm_total,
                pm_plugin
            ),
        );
    }
    let mut sys = procs::new_system();
    host.dispatch_config(&cfg);
    // on_start 钩子（对齐生产 dispatch('on_start')：弹窗启动清理 / 悬浮窗建窗等）
    {
        let log_tick = log.clone();
        let snap = match sys.as_mut() {
            Some(s) => procs::ProcSnapshot::take_with(s),
            None => procs::ProcSnapshot::take(),
        };
        let mut env = TickEnv {
            snapshot: &snap,
            log: &log_tick,
            app_dir: &app_dir_run,
            session_active: false,
            now: Instant::now(),
        };
        host.dispatch_on_start(&mut env);
    }
    let (on, total, degraded, errors) = host.health();
    *plugin_health.lock().unwrap_or_else(|e| e.into_inner()) = (on, total, degraded, errors);
    host.write_state(&app_dir_run);
    stage(8, "on-start+health", t_boot, &log);
    // 限速自应用延后到 stage=8 之后，避免冷启动自身处于 EcoQoS
    let _ = throttle::apply_idle_throttle();
    let mut phase = gates::Phase::Idle;
    let mut grace_until: Option<Instant> = None;
    let mut tick: u64 = 0;
    let poll = Duration::from_millis(500);
    const EVENT_IDLE_FACTOR: u64 = 15; // 2s × 15 = 30s（生产 EVENT_IDLE_FACTOR）
    const EVENT_ACTIVE_FACTOR: u64 = 5; // 0.4s × 5 = 2s（生产 EVENT_ACTIVE_FACTOR）
    let idle_base_ms: u64 = 2000;
    let fast_base_ms: u64 = 400;
    // 首拍立即执行：插件 on_start 已完成，但 on_tick 的首轮不该等满一个空闲节拍
    let mut last_tick = Instant::now() - Duration::from_secs(120);
    let mut watch_until: Option<Instant> = None; // 弹窗退出后继续快节拍监视
    let mut last_event_ok: Option<bool> = None;
    let mut last_update_seen: Option<Instant> = None; // 闸门 3 quiet 基准
    let log_tick = log.clone();
    // 插件热重载提示只打一遍（会话中不换插件，等 idle；对齐生产 _reload_noted）
    let mut reload_noted = false;
    loop {
        // 托盘隐藏窗口的消息泵：必须在拥有 TrayIcon 的线程（本线程）上泵，
        // 否则右键 WM_USER_TRAYICON 不会进入 tray_proc，菜单弹不出来。
        tray::pump_messages();
        // ⓪ 停止标记（对齐生产 stop.flag）：优雅退出，插件 on_exit 有机会收尾
        if stop_flag.exists() {
            log_tick.write("stop", "收到停止请求，守护退出");
            break;
        }
        // 面板「＋ / 垃圾桶」写下的插件变更标记：会话中不换插件（正在跑的
        // ACE 限速 / 弹窗监视会被打断），等 idle 再重载（对齐生产 reload flag）。
        if reload_flag.exists() {
            if phase != gates::Phase::Idle {
                if !reload_noted {
                    log_tick.write("plugin", "插件有变更，会话结束后重载");
                    reload_noted = true;
                }
            } else {
                let _ = std::fs::remove_file(&reload_flag);
                reload_noted = false;
                log_tick.write("plugin", "重建插件宿主（plugins_reload.flag）");
                // 对齐生产 reload_plugins：旧宿主先走 on_exit("reload") 收尾
                {
                    let log_exit = log_tick.clone();
                    let logger = move |s: &str| log_exit.write("plugin", s);
                    host.dispatch_on_exit("reload", &logger);
                }
                let reloaded = plugins_loader::load_all(&app_dir_run, &log_tick);
                // 旧、新 DLL 全部保活到本进程结束：插件可能起线程/窗口，不能 FreeLibrary
                libs.extend(reloaded.libs);
                host = reloaded.host;
                load_rounds += 1;
                host.dispatch_config(&cfg);
                {
                    let log_s = log_tick.clone();
                    let snap = match sys.as_mut() {
                        Some(s) => procs::ProcSnapshot::take_with(s),
                        None => procs::ProcSnapshot::take(),
                    };
                    let mut env = TickEnv {
                        snapshot: &snap,
                        log: &log_s,
                        app_dir: &app_dir_run,
                        session_active: false,
                        now: Instant::now(),
                    };
                    host.dispatch_on_start(&mut env);
                }
                let (on, total, degraded, errors) = host.health();
                *plugin_health.lock().unwrap_or_else(|e| e.into_inner()) =
                    (on, total, degraded, errors);
                host.write_state(&app_dir_run);
                {
                    let (pm_total, pm_plugin) = plugin_module_budget();
                    log_tick.write(
                        "plugin",
                        &format!(
                            "插件模块保活 loads={} lib_handles={} process_modules={} plugin_modules={}",
                            load_rounds,
                            libs.len(),
                            pm_total,
                            pm_plugin
                        ),
                    );
                }
            }
        }
        // ① 配置热加载：mtime 变了立即重读并分发（不等 tick）；
        // 管道配置补丁已落盘时强制无条件重读，避免 mtime 粒度导致漏刷新。
        let force_cfg_reload = config_refresh.swap(false, std::sync::atomic::Ordering::SeqCst);
        let cfg_reloaded = if force_cfg_reload {
            cfg.reload_now_checked(cfg_path)
        } else {
            cfg.reload_if_changed_checked(cfg_path)
        };
        if let Some(issues) = cfg_reloaded {
            log_tick.reload_limit(cfg_path);
            note_config_issues(&app_dir_run, &issues, &log_tick, &mut cfg_issue_sig);
            *watch_filter.write().unwrap_or_else(|e| e.into_inner()) = (
                cfg.watch_exes.clone(),
                cfg.exclude_processes.clone(),
            );
            host.dispatch_config(&cfg);
            let (on, total, degraded, errors) = host.health();
            *plugin_health.lock().unwrap_or_else(|e| e.into_inner()) = (on, total, degraded, errors);
            // R11/UI-B1：配置热重载后立即落盘 plugins_state.json 并触发当拍 on_tick，
            // 使热重开 desktop_hud / shutdown_bin 等在 <0.5s 内恢复窗口与监听（不等空闲 30s tick）
            host.write_state(&app_dir_run);
            wake.store(true, std::sync::atomic::Ordering::SeqCst);
            log_tick.write("cfg", "reloaded");
            // C23：图标风格切换即时换托盘图（生产 set_icon → NIM_MODIFY）
            if let Some(style) = tray.sync_icon_style(cfg_path) {
                log_tick.write(
                    "tray",
                    &format!("图标风格切换为 {}（热生效）", style.as_str()),
                );
            }
        }

        // ② 托盘事件（短轮询）
        match tray::poll_events() {
            tray::TrayAction::OpenPanel => {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).arg("gui").spawn();
                }
            }
            tray::TrayAction::Quit => {
                log_tick.write("stop", "quit from tray");
                break;
            }
            _ => {}
        }

        // ③ 插件 tick 节拍：事件健康感知 + 会话相位双速
        let event_ok = wmi_health.load(std::sync::atomic::Ordering::SeqCst);
        if last_event_ok != Some(event_ok) {
            log_tick.write(
                "events",
                if event_ok {
                    "事件通道健康：事件驱动唤醒，轮询降为低频兜底（空闲 30s / 会话 2s）"
                } else {
                    "事件通道不可用：回落轮询（空闲 2s / 会话 0.4s）"
                },
            );
            last_event_ok = Some(event_ok);
        }
        let in_session = phase != gates::Phase::Idle;
        let base_ms = if in_session { fast_base_ms } else { idle_base_ms };
        let factor = if event_ok {
            if in_session {
                EVENT_ACTIVE_FACTOR
            } else {
                EVENT_IDLE_FACTOR
            }
        } else {
            1
        };
        let popup_watching = watch_until.map(|t| Instant::now() < t).unwrap_or(false);
        let tick_interval = if popup_watching && !in_session {
            Duration::from_millis(fast_base_ms)
        } else {
            Duration::from_millis(base_ms * factor)
        };
        // WMI 命中 watch 名单 → 立即整轮 tick（事件驱动唤醒，判定仍走闸门）
        if wake.swap(false, std::sync::atomic::Ordering::SeqCst) {
            if let Some(t) = Instant::now().checked_sub(tick_interval) {
                last_tick = t;
            }
        }
        if last_tick.elapsed() >= tick_interval {
            last_tick = Instant::now();
            tick += 1;
            let snap = match sys.as_mut() {
                Some(s) => procs::ProcSnapshot::take_with(s),
                None => procs::ProcSnapshot::take(),
            };
            let now = Instant::now();
            // v0.7.15：会话判定合并游戏库名单（手工名单 ∪ 库识别 − exclude）
            let game_running = game_lib::game_watch_hit(&cfg, &lib.names(), &snap);
            // 闸门 3 基准：见到更新组件就刷新 last_update_seen
            if cfg
                .ace_throttle
                .update_processes
                .iter()
                .any(|u| snap.count_by_name(&u.to_lowercase()) > 0)
            {
                last_update_seen = Some(now);
            }

            let mut env = TickEnv {
                snapshot: &snap,
                log: &log_tick,
                app_dir: &app_dir_run,
                session_active: game_running,
                now,
            };

            // ④ 会话状态机（生产 idle→active→grace→idle；宽限期内闪断重进恢复）
            match phase {
                gates::Phase::Idle => {
                    if game_running {
                        phase = gates::Phase::Active;
                        log_tick.write("session", "START");
                        host.dispatch_session(SessionEvent::Start, &mut env);
                    }
                }
                gates::Phase::Active => {
                    if !game_running {
                        let g = cfg.exit_grace_sec.max(1);
                        phase = gates::Phase::Grace;
                        grace_until = Some(now + Duration::from_secs(g));
                        log_tick.write("session", &format!("游戏已退出，进入 {}s 宽限", g));
                        host.dispatch_session(SessionEvent::End, &mut env);
                        if cfg.popup_guard.enabled {
                            watch_until =
                                Some(now + Duration::from_secs(cfg.popup_guard.watch_sec));
                        }
                    }
                }
                gates::Phase::Grace => {
                    if game_running {
                        phase = gates::Phase::Active;
                        grace_until = None;
                        log_tick.write("session", "宽限期内重新进游戏，会话恢复");
                        // Resume（对齐生产 on_session_resume）：沿用会话，不重置插件状态
                        host.dispatch_session(SessionEvent::Resume, &mut env);
                    } else if grace_until.map(|t| now >= t).unwrap_or(true) {
                        if snap.entries.is_empty() {
                            // 生产 on_session_close 的 retry_close：取不到进程表时保持宽限重试
                            grace_until = Some(now + Duration::from_secs(2));
                            log_tick.write("session", "进程表为空，保持宽限 2s 后重试");
                        } else {
                            phase = gates::Phase::Idle;
                            grace_until = None;
                            log_tick.write("session", "宽限到期，会话收尾完成");
                            // 游戏结束提示（对齐生产 panel balloon：'游戏结束'）
                            if cfg.notify_game_end {
                                tray.balloon("游戏结束", "游戏已全部退出，守护回到空闲待命。");
                            }
                        }
                    }
                }
            }
            if let Some(t) = watch_until {
                if now >= t {
                    watch_until = None;
                }
            }

            // ⑤ 闸门判定（输入全部接真实数据）
            let blocker_set: std::collections::HashSet<String> = cfg
                .ace_cleanup
                .blockers
                .iter()
                .map(|s| s.to_lowercase())
                .collect();
            let blocker_running = snap.entries.iter().any(|e| blocker_set.contains(&e.name));
            let quiet_sec = match last_update_seen {
                Some(t) => Some(now.duration_since(t).as_secs()),
                // 从未见过更新组件 = 本来就静默（与生产「更新退出后静默 30s」同义）
                None => Some(u64::MAX),
            };
            let cooldown_left_sec =
                wbox_core::gates::cooldown_left_sec(&app_dir_run, cfg.ace_cleanup.cooldown_sec);
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let ace_age_sec = snap
                .entries
                .iter()
                .filter(|e| {
                    let n = e.name.to_ascii_lowercase();
                    n.starts_with("sguard") || n.starts_with("ace-")
                })
                .filter_map(|e| e.start_time_sec.map(|t| now_epoch.saturating_sub(t)))
                .min();
            let grace_left_sec = grace_until.map(|t| t.saturating_duration_since(now).as_secs());
            let verdict = gates::evaluate(&gates::GateInput {
                phase,
                grace_left_sec,
                blocker_running,
                ace_age_sec,
                quiet_sec,
                cooldown_left_sec,
            });
            log_tick.write(
                "tick",
                &format!(
                    "tick={} phase={:?} interval={}ms event={} blockers={} quiet={}s cooldown={}s verdict={:?}",
                    tick,
                    phase,
                    tick_interval.as_millis(),
                    event_ok,
                    blocker_running,
                    quiet_sec.map(|q| if q == u64::MAX { "-".to_string() } else { q.to_string() }).unwrap_or_else(|| "-".into()),
                    cooldown_left_sec,
                    verdict
                ),
            );

            host.dispatch_tick(&mut env);
            for n in host.drain_notices() {
                log_tick.write("plugin", &n);
            }
            let (on, total, degraded, errors) = host.health();
            *plugin_health.lock().unwrap_or_else(|e| e.into_inner()) =
                (on, total, degraded, errors);
            host.write_state(&app_dir_run);
        }

        // 睡眠期间继续泵消息，保证右键菜单/左键叫回窗口的延迟可接受；
        // 菜单本身在 tray_proc 的 TrackPopupMenu 里跑嵌套消息循环。
        let sleep_end = Instant::now() + poll;
        loop {
            tray::pump_messages();
            let now = Instant::now();
            if now >= sleep_end {
                break;
            }
            // P5/C40：空闲消息泵步长由 20ms 放宽至 100ms（空闲唤醒降 5×，托盘/停机响应仍 <=100ms）
            std::thread::sleep((sleep_end - now).min(Duration::from_millis(100)));
        }
    }

    // 优雅退出收尾（对齐生产 cleanup）：插件 on_exit（ACE 还原 / 关模型 /
    // 撤销关机 / 收悬浮窗）→ 清停止标记。契约：单插件 ≤2s。
    {
        let log_exit = log.clone();
        let logger = move |s: &str| log_exit.write("plugin", s);
        host.dispatch_on_exit("guard_stop", &logger);
    }
    let _ = std::fs::remove_file(&stop_flag);
    let _ = std::fs::remove_file(&reload_flag);
    let _ = std::fs::remove_file(&pid_path);
    {
        let (pm_total, pm_plugin) = plugin_module_budget();
        log.write(
            "plugin",
            &format!(
                "插件模块保活 loads={} lib_handles={} process_modules={} plugin_modules={} (exit: keep loaded, OS reclaims)",
                load_rounds,
                libs.len(),
                pm_total,
                pm_plugin
            ),
        );
    }
    log.write("stop", "守护已退出");
    // P20 dump 归因（pid 15064）：退出时 Vec<Library> 正常 Drop 会 FreeLibrary，
    // 而插件留下的线程/窗口可能还在执行已卸载 DLL 的代码，形成 0xC0000005。
    // 进程即将结束，这些 DLL 故意不卸载，交给操作系统在进程退出时回收。
    std::mem::forget(libs);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        dispatch_daemon_json, install_crash_hook, read_shutdown_alert, run_probe_with_timeout,
        DaemonCtx,
    };
    use serde_json::json;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    static CRASH_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn crash_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with("crash-") && n.ends_with(".log"))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// P11-2：v0.9.14 守护 status 回合的关机告警读取（shutdown_alert.tmp →
    /// degraded/errors 合并的数据源）。1 小时内有效 → (true, count)；
    /// 过期 / 损坏 / 缺失 = 无告警。测试文件放工程 target 下，不碰 LOCALAPPDATA。
    #[test]
    fn shutdown_alert_read_and_expiry() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target").join("test-tmp").join("p11_alert");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();

        // 新鲜告警：degraded=true，count 原样透传
        let fresh = dir.join("fresh.tmp");
        std::fs::write(&fresh, format!("{{\"ts\":{},\"count\":3}}", now)).unwrap();
        assert_eq!(read_shutdown_alert(&fresh), (true, 3));

        // count 缺失/为 0 → 至少按 1 计（红点必须亮）
        let zero = dir.join("zero.tmp");
        std::fs::write(&zero, format!("{{\"ts\":{}}}", now)).unwrap();
        assert_eq!(read_shutdown_alert(&zero), (true, 1));

        // 过期（>1h）：无告警
        let stale = dir.join("stale.tmp");
        std::fs::write(&stale, format!("{{\"ts\":{},\"count\":3}}", now - 3601)).unwrap();
        assert_eq!(read_shutdown_alert(&stale), (false, 0));

        // 损坏 JSON：无告警（不许因坏文件把面板打红或 panic）
        let bad = dir.join("bad.tmp");
        std::fs::write(&bad, "not-json").unwrap();
        assert_eq!(read_shutdown_alert(&bad), (false, 0));

        // 缺失：无告警
        assert_eq!(read_shutdown_alert(&dir.join("absent.tmp")), (false, 0));
    }

    #[test]
    fn panic_hook_writes_crash_report() {
        let _lock = CRASH_HOOK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wbox-c19-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let previous = install_crash_hook(dir.clone());
        let result = std::panic::catch_unwind(|| panic!("C19 crash hook test marker"));
        std::panic::set_hook(Box::new(move |info| previous(info)));
        assert!(result.is_err(), "catch_unwind 仍须捕获 panic，不被 hook 干扰");
        let found = crash_files(&dir).into_iter().any(|p| {
            std::fs::read_to_string(p)
                .map(|t| t.contains("C19 crash hook test marker"))
                .unwrap_or(false)
        });
        assert!(found, "panic hook 应写入 crash-*.log");
        let text = crash_files(&dir)
            .into_iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .find(|t| t.contains("C19 crash hook test marker"))
            .unwrap();
        assert!(text.contains("time:"), "{}", text);
        assert!(text.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))), "{}", text);
        assert!(text.contains("location:"), "{}", text);
        assert!(text.contains("message:"), "{}", text);
        assert!(text.contains("backtrace:"), "{}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selfcheck_wmi_hang_degrades_to_skip() {
        use std::time::{Duration, Instant};
        let started = Instant::now();
        let timed_out = run_probe_with_timeout(Duration::from_millis(40), || {
            std::thread::sleep(Duration::from_millis(200));
            9usize
        });
        assert!(timed_out.is_none(), "hung WMI probe must degrade to skip");
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "selfcheck must not wait for the hung probe"
        );
        assert_eq!(
            run_probe_with_timeout(Duration::from_millis(1000), || 7usize),
            Some(7)
        );
    }

    fn temp_cfg_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wbox-cmd-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn config_patch_validates_preserves_unknown_keys_and_triggers_refresh() {
        let dir = temp_cfg_dir("config-patch");
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"ui_skin":"midnight","ui_appearance":"dark","x_unknown":7,"afterburner":{"enabled":true,"path":"C:/ab"}}"#,
        )
        .unwrap();
        let refresh = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ctx = DaemonCtx {
            app_dir: dir.clone(),
            cfg_path: cfg_path.clone(),
            config_refresh: std::sync::Arc::clone(&refresh),
        };
        let resp = dispatch_daemon_json(
            &ctx,
            &json!({
                "cmd": "config_patch",
                "items": [
                    {"path": ["afterburner", "enabled"], "value": false},
                    {"path": ["ace_throttle", "delay_sec"], "value": 999},
                    {"path": ["desktop_hud", "position"], "value": "居中"},
                    {"path": ["icon_style"], "value": "black"},
                    {"path": ["ui_theme"], "value": "light"},
                    {"path": ["ui_appearance"], "value": "light"}
                ]
            }),
        )
        .expect("config_patch 应成功");
        assert_eq!(resp["ok"], true);
        assert!(
            refresh.load(std::sync::atomic::Ordering::SeqCst),
            "落盘后必须置位配置刷新标志"
        );
        let issues = resp["issues"].as_array().unwrap();
        assert!(issues.iter().any(|i| i["path"] == "ace_throttle.delay_sec"));
        assert!(issues.iter().any(|i| i["path"] == "desktop_hud.position"));
        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk["ui_skin"], "midnight", "未知键必须保留");
        assert_eq!(on_disk["x_unknown"], 7, "未知键必须保留");
        assert_eq!(on_disk["afterburner"]["enabled"], false);
        assert_eq!(on_disk["afterburner"]["path"], "C:/ab");
        assert_eq!(on_disk["ace_throttle"]["delay_sec"], 600, "越界值必须被 config_schema 压到上限");
        assert_eq!(on_disk["desktop_hud"]["position"], "top-right", "非法枚举必须回落默认");
        assert_eq!(on_disk["icon_style"], "black");
        assert_eq!(on_disk["ui_theme"], "light");
        assert_eq!(on_disk["ui_appearance"], "light", "主题双键必须同步");

        let got = dispatch_daemon_json(&ctx, &json!({"cmd": "config_get"})).unwrap();
        assert_eq!(got["ok"], true);
        assert_eq!(got["config"]["afterburner"]["enabled"], false);
        assert_eq!(got["config"]["ui_skin"], "midnight");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_commands_report_bad_json_and_unknown_command() {
        let dir = temp_cfg_dir("config-bad");
        let cfg_path = dir.join("config.json");
        let ctx = DaemonCtx {
            app_dir: dir.clone(),
            cfg_path: cfg_path.clone(),
            config_refresh: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        // 文件缺失：config_get 按空对象读取
        let resp = dispatch_daemon_json(&ctx, &json!({"cmd": "config_get"})).unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["config"], json!({}));
        // 损坏 JSON：明确报错且不覆写用户文件
        std::fs::write(&cfg_path, "{broken").unwrap();
        let err = dispatch_daemon_json(&ctx, &json!({"cmd": "config_get"})).unwrap_err();
        assert!(err.contains("解析失败"), "{}", err);
        let err = dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "config_patch", "items": [{"path": ["icon_style"], "value": "red"}]}),
        )
        .unwrap_err();
        assert!(err.contains("解析失败"), "{}", err);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "{broken");
        // 非对象顶层拒绝
        std::fs::write(&cfg_path, "[]").unwrap();
        assert!(dispatch_daemon_json(&ctx, &json!({"cmd": "config_get"})).is_err());
        // 未知命令/非法路径
        assert!(dispatch_daemon_json(&ctx, &json!({"cmd": "nope"})).is_err());
        assert!(dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "config_patch", "items": [{"path": [], "value": 1}]})
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_zip(path: &std::path::Path, entries: &[(&str, &[u8])]) {
        use std::io::Write;
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opt: zip::write::SimpleFileOptions = Default::default();
        for (name, data) in entries {
            z.start_file(*name, opt).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn daemon_plugin_commands_confirm_install_list_and_uninstall() {
        let dir = temp_cfg_dir("plugin-cmds");
        let ctx = DaemonCtx {
            app_dir: dir.clone(),
            cfg_path: dir.join("config.json"),
            config_refresh: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let zip_path = src.join("demo-1.0.0.zip");
        let sig = crate::plugin_sign::UNIT_SIG.replace('\n', "\\n");
        let manifest = format!(
            "{{\"id\":\"demo\",\"name\":\"演示插件\",\"version\":\"1.0.0\",\"entry\":\"fake.dll\",\
             \"toggle\":[\"afterburner_enabled\"],\"signature\":\"{}\",\
             \"settings\":[{{\"key\":\"desktop_hud.position\",\"type\":\"choice\",\"label\":\"位置\",\
             \"options\":[{{\"value\":\"top-right\",\"label\":\"右上\"}}]}}]}}",
            sig
        );
        make_test_zip(
            &zip_path,
            &[
                ("plugin.json", manifest.as_bytes()),
                ("fake.dll", crate::plugin_sign::UNIT_PAYLOAD),
            ],
        );
        let zip_str = zip_path.to_string_lossy().to_string();

        let confirm = dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "plugin_confirm", "zip": zip_str}),
        )
        .expect("确认信息应由守护生成");
        assert!(confirm["body"].as_str().unwrap().contains("演示插件"));

        let installed = dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "plugin_install", "zip": zip_str}),
        )
        .expect("zip 安装命令应成功");
        assert!(installed["message"].as_str().unwrap().contains("已安装"));
        assert!(dir.join("plugins").join("demo-1.0.0.zip").exists());
        assert!(dir.join("plugins_reload.flag").exists());

        let list = dispatch_daemon_json(&ctx, &json!({"cmd": "plugin_list"})).unwrap();
        let plugins = list["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0]["id"], "demo");
        assert_eq!(plugins[0]["name"], "演示插件");
        assert_eq!(
            plugins[0]["enabled"], true,
            "缺键 config 下应回落 production_defaults（afterburner_enabled=true）"
        );
        assert_eq!(
            plugins[0]["settings"][0]["default"], "top-right",
            "设置项默认值必须由守护按生产默认值补全"
        );

        let uninstalled =
            dispatch_daemon_json(&ctx, &json!({"cmd": "plugin_uninstall", "id": "demo"}))
                .expect("卸载命令应成功");
        assert!(uninstalled["message"].as_str().unwrap().contains("已卸载"));
        assert!(!dir.join("plugins").join("demo-1.0.0.zip").exists());
        let list2 = dispatch_daemon_json(&ctx, &json!({"cmd": "plugin_list"})).unwrap();
        assert!(list2["plugins"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_guard_stop_and_error_paths_are_wired() {
        let dir = temp_cfg_dir("guard-cmds");
        let ctx = DaemonCtx {
            app_dir: dir.clone(),
            cfg_path: dir.join("config.json"),
            config_refresh: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let stop = dispatch_daemon_json(&ctx, &json!({"cmd": "guard_stop"})).unwrap();
        assert_eq!(stop["ok"], true);
        assert!(dir.join("stop.flag").exists(), "停止守护命令应写 stop.flag");
        assert!(dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "guard_autostart_set"})
        )
        .is_err());
        assert!(dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "plugin_confirm", "zip": dir.join("missing.zip").to_string_lossy()})
        )
        .is_err());
        assert!(dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "plugin_uninstall", "id": "../escape"})
        )
        .is_err());
        let diag = dispatch_daemon_json(&ctx, &json!({"cmd": "diag_export"})).unwrap();
        let path = diag["path"].as_str().unwrap();
        assert!(std::path::Path::new(path).exists(), "诊断包应已生成: {}", path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[should_panic(expected = "C19 should_panic final marker")]
    fn panic_hook_should_panic_generates_crash_file() {
        let _lock = CRASH_HOOK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wbox-c19-should-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let previous = install_crash_hook(dir.clone());
        let inner = std::panic::catch_unwind(|| panic!("C19 should_panic inner marker"));
        assert!(inner.is_err());
        let found = crash_files(&dir).into_iter().any(|p| {
            std::fs::read_to_string(p)
                .map(|t| t.contains("C19 should_panic inner marker"))
                .unwrap_or(false)
        });
        assert!(found, "should_panic 场景也必须落盘 crash-*.log");
        std::panic::set_hook(Box::new(move |info| previous(info)));
        panic!("C19 should_panic final marker");
    }
}
