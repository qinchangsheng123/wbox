// 守护主循环与配置问题日志，从 main.rs 拆出（P5）；P3/P4 的令牌与看门狗接线也在此。

use wbox_core::plugin::{SessionEvent, TickEnv};
use wbox_core::{config, config_schema, events, gates, game_lib, procs, throttle, wmi_events};
use std::time::{Duration, Instant};

use crate::commands::{DaemonCtx, dispatch_daemon_json};
use crate::{pipe, plugins_loader, single, tray};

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
    if let Err(e) = config::write_config_issues_file(&path, issues, env!("CARGO_PKG_VERSION")) {
        log.write("config", &format!("写 config_issues.json 失败: {}", e));
    }
}

/// 把插件宿主治理事件（超时/degraded/降频/工作线程异常）显著写入守护日志。
fn log_host_notices(host: &mut wbox_core::plugin::PluginHost, log: &events::EventLog) {
    for n in host.drain_notices() {
        log.write("plugin", &format!("告警：{}", n));
    }
}


/// 守护主循环（v0.7.10 对齐生产的节拍与语义）：
/// ① 500ms 短轮询只做配置热加载与托盘消息（<0.1% CPU）
/// ② 插件 tick 走双速节拍：事件通道健康时空闲 2s×15=30s、会话 0.4s×5=2s；
///    事件不健康回落 2s / 0.4s；弹窗监视期强制 0.4s（漏窗代价高于 CPU）
/// ③ 会话状态机 idle→active→grace→idle，宽限期内闪断重进恢复为 active
/// ④ 闸门输入接真实 blocker / quiet / cooldown（此前硬编码 false/None/0）
pub(crate) fn cmd_run() -> Result<(), String> {
    let cfg_path = std::path::Path::new("config.json");
    // 启动即按 schema 校验：坏类型/越界值能被修正的修正，修不了的回落默认，
    // 问题写 config_issues.json；配置缺失/损坏/有修复项时保守禁用破坏性插件，
    // 且绝不把默认值回写覆盖用户已有 config.json。
    let (mut cfg, cfg_issues, cfg_load_err) = config::Config::load_for_daemon(cfg_path);
    // instance_key 不进 Config 结构体（v0.9.12 教训：Config 布局是插件 ABI 的
    // 隐式契约，插件 DLL 按编译期偏移读字段；结构体加字段 = 老 DLL 读垃圾，
    // 分配崩）。只从原始 JSON 解析：非空时互斥量名加后缀，沙箱实例与
    // 常驻实例互不排斥。
    let inst_key = config::instance_key_from_file(cfg_path);
    if let Err(e) = single::validate_instance_key(&inst_key) {
        return Err(format!(
            "配置 config.json 的 instance_key 非法（不修改配置文件，请修正后重启）: {}",
            e
        ));
    }
    let mutex = single::acquire_keyed(&inst_key)?;
    let _ = &mutex; // 保活

    let app_dir_run = std::env::current_dir().unwrap_or_default();
    // guard.pid（v0.9.12）：安装器 RealTask::stop 的存活判据；
    // 优雅退出时删除，崩溃残留由 stop 侧 process_alive 兜底
    let pid_path = app_dir_run.join("guard.pid");
    let log = events::EventLog::new(&app_dir_run);
    log.write("start", &format!("wbox-rs v{}", env!("CARGO_PKG_VERSION")));
    if let Err(e) = std::fs::write(&pid_path, std::process::id().to_string()) {
        log.write(
            "startup",
            &format!("写 guard.pid 失败（安装器优雅停判活可能退化）: {}", e),
        );
    }
    let mut cfg_issue_sig = String::new();
    if let Some(e) = &cfg_load_err {
        log.write(
            "config",
            &format!(
                "严重：配置读取/解析失败，已启用保守安全回退（禁用破坏性/系统修改插件；不写回 config.json）: {}",
                e
            ),
        );
    } else if !cfg_issues.is_empty() {
        log.write(
            "config",
            &format!(
                "警告：配置校验发现 {} 处异常，已按保守模式禁用破坏性/系统修改插件并继续运行（不写回 config.json）",
                cfg_issues.len()
            ),
        );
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

    // P3：每会话随机令牌，写入按 instance_key/pipe_name 隔离且 ACL 收紧的运行期文件；
    // Drop 时清理。令牌本身不写任何日志。
    let auth_token = pipe::generate_auth_token();
    let _token_guard = match pipe::AuthTokenFile::create(
        &app_dir_run,
        &inst_key,
        &cfg.pipe_name,
        &auth_token,
    ) {
        Ok(g) => {
            log.write("auth", "会话令牌文件已就绪（同用户受控可读）");
            Some(g)
        }
        Err(e) => {
            log.write(
                "auth",
                &format!("严重：会话令牌文件创建失败，写/控制命令将返回 AUTH_REQUIRED: {}", e),
            );
            None
        }
    };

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
                let (alert_on, alert_errors) =
                    crate::platform::state::read_shutdown_alert(&alert_path);
                serde_json::json!({
                    "wmi": wmi.load(std::sync::atomic::Ordering::SeqCst),
                    "on": on,
                    "total": total,
                    "degraded": degraded != 0 || alert_on,
                    "errors": errors + alert_errors,
                })
                .to_string()
            };
        let mut ctx = DaemonCtx::new(
            app_dir_run.clone(),
            cfg_path.to_path_buf(),
            std::sync::Arc::clone(&config_refresh),
            auth_token.clone(),
        );
        ctx.log = log.clone();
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
        let (pm_total, pm_plugin) = crate::platform::plugin_module_budget();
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
    log_host_notices(&mut host, &log);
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
        log_host_notices(&mut host, &log);
    }
    let (on, total, degraded, errors) = host.health();
    *plugin_health.lock().unwrap_or_else(|e| e.into_inner()) = (on, total, degraded, errors);
    host.write_state(&app_dir_run);
    stage(8, "on-start+health", t_boot, &log);
    // 限速自应用延后到 stage=8 之后，避免冷启动自身处于 EcoQoS
    if let Err(e) = throttle::apply_idle_throttle() {
        log.write("startup", &format!("Idle 限速自应用失败（继续运行）: {}", e));
    }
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
                log_host_notices(&mut host, &log_tick);
                let reloaded = plugins_loader::load_all(&app_dir_run, &log_tick);
                // 旧、新 DLL 全部保活到本进程结束：插件可能起线程/窗口，不能 FreeLibrary
                libs.extend(reloaded.libs);
                host = reloaded.host;
                load_rounds += 1;
                host.dispatch_config(&cfg);
                log_host_notices(&mut host, &log_tick);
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
                    log_host_notices(&mut host, &log_tick);
                }
                let (on, total, degraded, errors) = host.health();
                *plugin_health.lock().unwrap_or_else(|e| e.into_inner()) =
                    (on, total, degraded, errors);
                host.write_state(&app_dir_run);
                {
                    let (pm_total, pm_plugin) = crate::platform::plugin_module_budget();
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
            log_host_notices(&mut host, &log_tick);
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
                if let Err(e) = crate::platform::launch_gui_panel() {
                    log_tick.write("gui", &format!("打开面板失败: {}", e));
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
                        // 新会话开始：立即取消可能挂起的会话后托盘残影扫描
                        tray::cancel_session_nudge();
                        host.dispatch_session(SessionEvent::Start, &mut env);
                        log_host_notices(&mut host, &log_tick);
                    }
                }
                gates::Phase::Active => {
                    if !game_running {
                        let g = cfg.exit_grace_sec.max(1);
                        phase = gates::Phase::Grace;
                        grace_until = Some(now + Duration::from_secs(g));
                        log_tick.write("session", &format!("游戏已退出，进入 {}s 宽限", g));
                        host.dispatch_session(SessionEvent::End, &mut env);
                        log_host_notices(&mut host, &log_tick);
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
                        tray::cancel_session_nudge();
                        // Resume（对齐生产 on_session_resume）：沿用会话，不重置插件状态
                        host.dispatch_session(SessionEvent::Resume, &mut env);
                        log_host_notices(&mut host, &log_tick);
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
                            // 方案 A：会话结束后延迟 2s 异步扫描托盘残影（小飞机/GamePP 等联动关闭后的通知区假图标）
                            let lg = log_tick.clone();
                            tray::nudge_async_after_session(move |msg| lg.write("tray", &msg));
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
            let cooldown_left_sec = wbox_core::gates::cooldown_left_sec(
                crate::platform::state::ace_last_clean_ts(&app_dir_run),
                crate::platform::state::now_secs_f64(),
                cfg.ace_cleanup.cooldown_sec,
            );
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
            log_host_notices(&mut host, &log_tick);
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
        log_host_notices(&mut host, &log);
    }
    let _ = std::fs::remove_file(&stop_flag);
    let _ = std::fs::remove_file(&reload_flag);
    let _ = std::fs::remove_file(&pid_path);
    {
        let (pm_total, pm_plugin) = crate::platform::plugin_module_budget();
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
