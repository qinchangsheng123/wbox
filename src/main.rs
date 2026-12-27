// wbox-rs 入口：selfcheck（无界面自检）/ events（WMI 订阅冒烟）/ run（守护）/ gui（面板）
// release 隐藏控制台窗口：GUI 面板不该带黑框，对齐生产版双击即开面板
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cli;
mod commands;
mod crash_hook;
mod daemon;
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
mod selfcheck;
mod single;
mod tray;

use wbox_core::config;
use wbox_core::events;

use std::process::ExitCode;

fn main() -> ExitCode {
    let _crash_hook_previous =
        crash_hook::install_crash_hook(std::env::current_dir().unwrap_or_default());
    let arg = std::env::args().nth(1).unwrap_or_else(|| "selfcheck".into());
    let r = match arg.as_str() {
        "selfcheck" => selfcheck::cmd_selfcheck(),
        "events" => cli::cmd_events(),
        "diag" => cli::cmd_diag(),
        "run" => daemon::cmd_run(),
        "gui" => cli::cmd_gui(),
        "plugins" => cli::cmd_plugins(),
        "plugin" => {
            let id = std::env::args().nth(2).unwrap_or_default();
            cli::cmd_plugin(&id)
        }
        "plugin-install" => {
            let zip = std::env::args().nth(2).unwrap_or_default();
            cli::cmd_plugin_install(&zip)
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

#[cfg(test)]
mod tests {
    use crate::platform::state::read_shutdown_alert;
    use std::time::{SystemTime, UNIX_EPOCH};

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
}
