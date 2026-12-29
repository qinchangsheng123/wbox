// 无界面自检（selfcheck）与带超时探测辅助，从 main.rs 拆出（P5）。

use wbox_core::{ace, config, events, gates, procs, throttle, wmi_events};
use std::time::Duration;

use crate::commands::build_plugin_metadata;
use crate::{pipe, plugins_loader};

pub(crate) fn cmd_selfcheck() -> Result<(), String> {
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
    let cwd = std::env::current_dir().unwrap_or_default();
    let plugins_found =
        build_plugin_metadata(&cwd, &cwd.join("config.json")).unwrap_or_default();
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
    let allow_unsigned = config::allow_unsigned_plugins_from_file(&app_dir.join("config.json"));
    let loaded = plugins_loader::load_all(&app_dir, &log, allow_unsigned);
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


#[cfg(test)]
mod tests {
    use super::run_probe_with_timeout;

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
}
