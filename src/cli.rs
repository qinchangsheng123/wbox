// CLI 子命令（gui / events / diag / plugins / plugin / plugin-install），从 main.rs 拆出（P5）。

use wbox_core::{config, events, game_lib, procs, wmi_events};
use wbox_core::plugin::{SessionEvent, TickEnv};
use std::time::{Duration, Instant};

use crate::{gui_cpui, guardctl, plugins_loader, single};

/// C14：GUI 单实例。互斥量沿用 `wbox-rs-single-instance` 命名空间，
/// 用 `-gui` 后缀与守护进程的实例 key 隔离；第二个 GUI 只负责激活已有窗口。
pub(crate) fn cmd_gui() -> Result<(), String> {
    match single::acquire_keyed("gui") {
        Ok(_gui_mutex) => gui_cpui::run(),
        Err(_) => {
            let found = single::signal_gui_activate() || crate::platform::activate_existing_gui();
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


pub(crate) fn cmd_events() -> Result<(), String> {
    println!("订阅 Win32_ProcessStartTrace 6 秒…");
    let n = wmi_events::run_for(Duration::from_secs(6), |t| {
        println!("  start pid={} name={}", t.process_id, t.process_name);
    })?;
    println!("共 {} 条事件", n);
    Ok(())
}


/// C20：生成诊断包并输出 zip 路径（复用 guardctl::bundle_diag）。
pub(crate) fn cmd_diag() -> Result<(), String> {
    let app_dir = std::env::current_dir().unwrap_or_default();
    let path = guardctl::bundle_diag_with(
        &app_dir,
        crate::platform::state::resolve_guard_task(),
        crate::platform::state::plugin_state_files(),
    )?;
    println!("{}", path);
    Ok(())
}


/// 安装 zip 插件包（拷入 plugins/ 并解压验证；写热重载标记，守护空闲时自动生效）
pub(crate) fn cmd_plugin_install(zip: &str) -> Result<(), String> {
    if zip.is_empty() {
        return Err("用法: wbox-rs plugin-install <zip 路径>".into());
    }
    let app_dir = std::env::current_dir().unwrap_or_default();
    let allow_unsigned = config::allow_unsigned_plugins_from_file(&app_dir.join("config.json"));
    let msg = plugins_loader::install_zip(&app_dir, std::path::Path::new(zip), allow_unsigned)?;
    println!("[plugin-install] {}", msg);
    Ok(())
}


/// 列出插件
pub(crate) fn cmd_plugins() -> Result<(), String> {
    let app_dir = std::env::current_dir().unwrap_or_default();
    let log = events::EventLog::new(&app_dir);
    let allow_unsigned = config::allow_unsigned_plugins_from_file(&app_dir.join("config.json"));
    let loaded = plugins_loader::load_all(&app_dir, &log, allow_unsigned);
    let _libs = loaded.libs;
    let host = loaded.host;
    println!("已安装插件: {:?}", host.ids());
    println!("真机单插件实验: wbox-rs plugin <id>（会话判定同 run，无托盘/管道，Ctrl+C 退出）");
    Ok(())
}


/// 真机插件实验：headless 循环只跑指定插件（逗号分隔多个），5s 一轮，状态变化直接打印到控制台
pub(crate) fn cmd_plugin(ids_arg: &str) -> Result<(), String> {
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

    let allow_unsigned = config::allow_unsigned_plugins_from_file(&app_dir.join("config.json"));
    let loaded = plugins_loader::load_all(&app_dir, &log, allow_unsigned);
    let _libs = loaded.libs;
    let mut host = loaded.host;
    host.retain_ids(&ids)?;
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
        // 实验入口复用 PluginHost 的工作线程看门狗与 panic 隔离，不再直接调插件对象。
        host.dispatch_config(&cfg);
        if let Some(ev) = transition {
            host.dispatch_session(ev, &mut env);
        }
        host.dispatch_tick(&mut env);
        for n in host.drain_notices() {
            eprintln!("[plugin-run] {}", n);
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
