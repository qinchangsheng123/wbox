// 内置插件自身版本（v0.7.10 起引入）。
//
// 以前插件版本直接沿用 Cargo.toml 的 exe 版本（gui/registry.rs 的 BUILD_VERSION），
// 结果是「守护升一个补丁号，八个插件一起升」，面板上看不出哪个插件真的改过，
// 也没法像正式版那样按插件独立发版（afterburner 2.2.2 / desktop_hud 1.7.4…）。
//
// 口径：插件版本按「插件功能」迭代，exe 版本按「内核/宿主」迭代，两者解耦。
// 初始值 = 该插件在 Rust 侧达到的可用功能集：
//   - 全部 1.0.0：对应正式版同名插件的核心能力已对齐并跑通；
//   - desktop_hud 1.1.0：v0.7.10 起改为采样线程独立（对齐正式版 v1.6.0 三段模型），
//     是 1.0.0（单线程 WM_TIMER 采样）之后的一次结构升级。
//
// 新增插件时在这里登记；未登记返回 "0.0.0"，plugins_state.json 会如实暴露。
//
// v0.7.14（2026-12-08 对齐正式版 12-04~12-05 减法批次，各插件升 minor）：
//   - afterburner 1.1.0 / gamepp 1.1.0：删 close_delay_sec 倒计时，退出宽限统一走内核 exit_grace_sec；
//   - desktop_hud 1.2.0：删 6 个偏好键（hide_in_game/gpu_select/gpu_luid/pct_decimals/
//     warn_percent/high_percent，阈值钉死 70/90）、prefs 面板键优先语义（v1.7.4 _panel_keys）；
//   - popup 1.1.0：删 delay_sec；
//   - shutdown_bin 1.1.0：删 clean_on_logoff（注销固定不清理）；
//   - idle_shutdown 1.1.0：删 legacy_stop_dir（取消口只认插件数据目录）。
// v0.9.0（2026-12-10 对齐正式版守护/插件缺口批次）：
//   - ace 1.1.0：限速崩溃恢复快照（v2.2.1）+ 决策记录落盘（v2.1.0 语义）+ on_exit 还原；
//   - 其余插件版本不动（本批改动在宿主 API：Resume 事件 / on_start / on_exit）。
// v0.9.18（2026-12-15，HUD 透明回归）：desktop_hud 1.2.5：桌面常驻优先在创建
//   阶段直接建 WorkerW 的 WS_CHILD 子窗（事后 SetParent 的 WS_POPUP 窗在此
//   环境会丢失 LWA_ALPHA，显示成不透明纯色）；该机制失败时回退顶层 +
//   HWND_BOTTOM，顶层分层透明。热重载保留旧模块时类名冲突改为递增重试。
pub const AFTERBURNER: &str = "1.1.2";
pub const GAMEPP: &str = "1.1.2";
pub const ACE: &str = "1.1.2";
pub const POPUP: &str = "1.1.2";
pub const DESKTOP_HUD: &str = "1.2.10";
// v0.9.14（2026-12-11，P10）：关机失败可见性批次——SeShutdownPrivilege 启用修复、
// 失败退避重试 + 告警文件（*.tmp）点亮面板红点，不再静默。
// idle_shutdown 1.3.0（2026-12-23）：删豆包工作监视与飞牛 NAS 联动两个设置项；
// 监控名单新增 反重力 Antigravity / dsh(DeepSeek Harness) / Orca（进程 CPU + 会话目录）。
pub const IDLE_SHUTDOWN: &str = "1.3.0";
pub const SHUTDOWN_BIN: &str = "1.1.2";
pub const LOCAL_AI: &str = "1.0.2";

pub fn of(id: &str) -> &'static str {
    match id {
        "afterburner" => AFTERBURNER,
        "gamepp" => GAMEPP,
        "ace" => ACE,
        "popup" => POPUP,
        "desktop_hud" => DESKTOP_HUD,
        "idle_shutdown" => IDLE_SHUTDOWN,
        "shutdown_bin" => SHUTDOWN_BIN,
        "local_ai" => LOCAL_AI,
        _ => "0.0.0",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_builtin_plugin_has_own_version() {
        // zip 化后 build_all 不存在；表内 8 个常量都必须登记且 != 0.0.0
        for id in [
            "afterburner", "gamepp", "ace", "popup",
            "desktop_hud", "idle_shutdown", "shutdown_bin", "local_ai",
        ] {
            let v = super::of(id);
            assert_ne!(v, "0.0.0", "插件 {id} 未在 plugin_versions 登记版本");
        }
        assert_eq!(super::of("unknown"), "0.0.0");
    }
}
