// 配置：镜像 WBOX config.json 的关键常量键，mtime 热加载（对应 WBOX 的 mtime 热加载约定）

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::SystemTime;

/// 守护心跳管道名（pipe.rs / gui 共用，迁入 core 使 config 自包含）
pub const PIPE_NAME: &str = r"\\.\pipe\wbox-rs-beat";

fn d_grace() -> u64 {
    crate::gates::GRACE_SEC
}
fn d_ace_age() -> u64 {
    crate::gates::ACE_AGE_MIN_SEC
}
fn d_quiet() -> u64 {
    crate::gates::QUIET_SEC
}
fn d_cooldown() -> u64 {
    crate::gates::COOLDOWN_SEC
}
fn d_tick() -> u64 {
    crate::gates::TICK_SEC
}
/// 游戏退出后的宽限期（生产 exit_grace_sec 默认 8）：期间保持 Grace 态，
/// 闪断重进游戏可拉回 Active，宽限到期才 dispatch 会话结束。
fn d_exit_grace() -> u64 {
    8
}
fn d_pipe() -> String {
    PIPE_NAME.to_string()
}
fn d_watch() -> Vec<String> {
    // WBOX 生产游戏：CF crossfire.exe、逆战 TGame.exe；
    // 金铲铲之战 jkchess_hd.exe 是本机部署的手工条目（库扫描选不到它的主 exe）
    vec![
        "crossfire.exe".into(),
        "TGame.exe".into(),
        "jkchess_hd.exe".into(),
    ]
}
fn d_true() -> bool {
    true
}
fn d_false() -> bool {
    false
}
fn d6() -> u64 {
    6
}
fn d30() -> u64 {
    30
}
fn d_rtss() -> Vec<String> {
    // 与 core_defaults.py rtss_processes 逐项一致（desktopoverlayhost → encoderserver → rtss）
    vec![
        "desktopoverlayhost.exe".into(),
        "desktopoverlayhost64.exe".into(),
        "desktopoverlayhostloader.exe".into(),
        "encoderserver.exe".into(),
        "encoderserver64.exe".into(),
        "rtss.exe".into(),
        "rtsshooksloader.exe".into(),
        "rtsshooksloader64.exe".into(),
    ]
}
fn d_probe() -> Vec<String> {
    // idle_shutdown v1.3.0（2026-12-23 按用户要求）：监控 WorkBuddy / Qoder /
    // 反重力 Antigravity / dsh(DeepSeek Harness) / Orca；豆包工作移除。
    // WorkBuddy-app.exe 才是桌面主程序（versions\<ver>\ 下），workbuddy.exe 只是启动器；
    // dsh-cua-windows.exe 是 dsh 的电脑操作工作进程（任务期间吃 CPU）。
    vec![
        "workbuddy.exe".into(),
        "WorkBuddy-app.exe".into(),
        "qoder.exe".into(),
        "Antigravity.exe".into(),
        "DeepSeek Harness.exe".into(),
        "dsh-cua-windows.exe".into(),
        "Orca.exe".into(),
        "python.exe".into(),
        "pythonw.exe".into(),
    ]
}
fn d_night() -> String {
    "night".into()
}
fn d10() -> u64 {
    10
}
fn d60() -> u64 {
    60
}
fn d_cpu_max() -> f64 {
    8.0
}
fn d_reason() -> String {
    "WorkBuddy/Qoder 任务已完成，按计划关机".into()
}

/// 联动插件配置（afterburner / gamepp 共用结构；键名风格对齐 WBOX）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LinkageConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default)]
    pub path: String,
    /// 启动参数（如游戏加加需要 "/main"；生产插件没有此键，是桌面快捷方式揭示的）
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub processes: Vec<String>,
    #[serde(default = "d_true")]
    pub manage_family: bool,
    #[serde(default = "d_true")]
    pub force_close: bool,
    #[serde(default = "d6")]
    pub close_wait_sec: u64,
    #[serde(default = "d30")]
    pub relaunch_sec: u64,
}

impl Default for LinkageConf {
    fn default() -> Self {
        // 占位默认：on_config 注入前不动作（enabled=false）
        LinkageConf {
            enabled: false,
            path: String::new(),
            args: String::new(),
            processes: Vec::new(),
            manage_family: false,
            force_close: true,
            close_wait_sec: 6,
            relaunch_sec: 30,
        }
    }
}

/// 空闲关机配置（安全边界：默认夜窗 + 默认关 + 宁可不关；Default 统一委托 serde 缺省）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IdleShutdownConf {
    #[serde(default = "d_false")]
    pub enabled: bool,
    /// night = 00:00-08:00；evening = 20:00-23:59；always = 全天
    #[serde(default = "d_night")]
    pub window: String,
    #[serde(default = "d10")]
    pub idle_minutes: u64,
    /// 关机倒计时秒（期间出现 stop.flag 即取消）
    #[serde(default = "d60")]
    pub countdown_sec: u64,
    /// 判「任务在忙」的进程名（在跑 = 忙；快照为空视为忙，宁可不关）
    #[serde(default = "d_probe")]
    pub probe_processes: Vec<String>,
    #[serde(default = "d_true")]
    pub require_activity: bool,
    #[serde(default = "d_true")]
    pub require_idle_input: bool,
    #[serde(default = "d_true")]
    pub watch_workbuddy: bool,
    #[serde(default = "d_true")]
    pub watch_qoder: bool,
    /// 废弃（idle_shutdown v1.3.0 起插件不再读取）：豆包工作监视已按用户要求删除。
    /// 字段保留只为维持 Config 布局冻结（隐式 ABI），勿删勿挪。
    #[serde(default = "d_true")]
    pub watch_doubao: bool,
    /// 废弃（idle_shutdown v1.3.0 起插件不再读取）：飞牛 NAS 联动已按用户要求删除。
    /// 字段保留只为维持 Config 布局冻结（隐式 ABI），勿删勿挪。
    #[serde(default)]
    pub nas_shutdown: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "d30")]
    pub poll_sec: u64,
    #[serde(default = "d_cpu_max")]
    pub cpu_max: f64,
    /// 废弃（idle_shutdown v1.3.0 起插件不再读取）：NAS 联动辅助脚本路径。
    /// 字段保留只为维持 Config 布局冻结（隐式 ABI），勿删勿挪。
    #[serde(default)]
    pub nas_helper: String,
    #[serde(default = "d_reason")]
    pub shutdown_reason: String,
}

impl Default for IdleShutdownConf {
    fn default() -> Self {
        // 单一来源：字段缺省值只由上面的 #[serde(default...)] 定义；
        // 缺省关闭（enabled=false），与字段缺省/注释保持完全一致。
        serde_json::from_str("{}").unwrap()
    }
}

/// 弹窗拦截配置（逐键对齐 core_defaults.POPUP_DEFAULTS，安全值不能改）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PopupConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_watch_sec")]
    pub watch_sec: u64,
    #[serde(default)]
    pub scan_interval_sec: u64,
    #[serde(default = "d_true")]
    pub early_close_enabled: bool,
    #[serde(default = "d_early_tries")]
    pub early_max_tries: u32,
    #[serde(default = "d_true")]
    pub kill_tree: bool,
    #[serde(default = "d_popup_procs")]
    pub process_names: Vec<String>,
    #[serde(default = "d_path_hints")]
    pub path_hints: Vec<String>,
    #[serde(default = "d_title_kw")]
    pub title_keywords: Vec<String>,
    #[serde(default = "d_path_kw")]
    pub path_keywords: Vec<String>,
    #[serde(default = "d_protect")]
    pub protect_names: Vec<String>,
    #[serde(default)]
    pub log_all_new: bool,
    #[serde(default)]
    pub observe_only: bool,
}

impl Default for PopupConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_watch_sec() -> u64 {
    90
}
fn d_early_tries() -> u32 {
    8
}
fn d_popup_procs() -> Vec<String> {
    vec!["clientbrowser.exe".into()]
}
fn d_path_hints() -> Vec<String> {
    vec!["\\clientbrowser2\\".into()]
}
fn d_title_kw() -> Vec<String> {
    vec!["直播".into(), "赛事".into(), "zhibo".into(), "live".into()]
}
fn d_path_kw() -> Vec<String> {
    vec![
        "wegame".into(),
        "txgame".into(),
        "wegameapps".into(),
        "tencent".into(),
        "tcls".into(),
    ]
}
fn d_protect() -> Vec<String> {
    vec![
        "explorer.exe".into(),
        "wegame.exe".into(),
        "wegame_env.exe".into(),
        "tcls_core.exe".into(),
        "tgame.exe".into(),
        "qq.exe".into(),
        "wechat.exe".into(),
        "weixin.exe".into(),
        "tim.exe".into(),
        "qqprotect.exe".into(),
    ]
}

/// ACE 清理配置（逐键对齐 core_defaults.ACE_CLEANUP_DEFAULTS，闸门参数不能跟着配置目录变）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AceCleanupConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_grace")]
    pub grace_sec: u64,
    #[serde(default = "d_ace_age")]
    pub min_ace_age_sec: u64,
    #[serde(default = "d_quiet")]
    pub quiet_after_update_sec: u64,
    #[serde(default = "d_cooldown")]
    pub cooldown_sec: u64,
    #[serde(default = "d_eval")]
    pub eval_interval_sec: u64,
    #[serde(default = "d_max_idle")]
    pub max_idle_sec: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "d_ace_procs")]
    pub ace_processes: Vec<String>,
    #[serde(default = "d_ace_svcs")]
    pub ace_services: Vec<String>,
    #[serde(default = "d_ace_blockers")]
    pub blockers: Vec<String>,
}

impl Default for AceCleanupConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_eval() -> u64 {
    60
}
fn d_max_idle() -> u64 {
    1200
}
fn d_ace_procs() -> Vec<String> {
    vec![
        "SGuard64.exe".into(),
        "SGuardSvc64.exe".into(),
        "ACE-Service64.exe".into(),
        "ACE-Tray.exe".into(),
        "ACE-Helper.exe".into(),
        "ACE-Base64.exe".into(),
    ]
}
fn d_ace_svcs() -> Vec<String> {
    vec![
        "AntiCheatExpert Service".into(),
        "AntiCheatExpert Protection".into(),
    ]
}
fn d_ace_blockers() -> Vec<String> {
    vec![
        "SGuardUpdate64.exe".into(),
        "ACE-Setup64.exe".into(),
        "TASLogin.exe".into(),
        "TP3Helper.exe".into(),
        "GameLoader.exe".into(),
        "ACE-Helper.exe".into(),
    ]
}

/// ACE 限速配置（逐键对齐 core_defaults.ACE_THROTTLE_DEFAULTS）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AceThrottleConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_th_procs")]
    pub processes: Vec<String>,
    #[serde(default = "d_th_updates")]
    pub update_processes: Vec<String>,
    #[serde(default = "d_th_delay")]
    pub delay_sec: u64,
    /// IoPriority 值（0=VeryLow）
    #[serde(default)]
    pub io_priority: u32,
    #[serde(default)]
    pub affinity_last_core: bool,
}

impl Default for AceThrottleConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_th_procs() -> Vec<String> {
    vec![
        "SGuard64.exe".into(),
        "SGuardSvc64.exe".into(),
        "ACE-Service64.exe".into(),
    ]
}
fn d_th_updates() -> Vec<String> {
    vec![
        "SGuardUpdate64.exe".into(),
        "SGuardUpdate.exe".into(),
        "ACE-Update.exe".into(),
        "ACE-Update64.exe".into(),
    ]
}
fn d_th_delay() -> u64 {
    20
}

/// 关机清回收站配置（对齐生产 DEFAULT_CONFIG；enabled 与生产一致默认开）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ShutdownBinConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_max_wait")]
    pub max_wait_sec: u32,
}

impl Default for ShutdownBinConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_max_wait() -> u32 {
    20
}

/// 本地 AI 按需启停配置（逐键对齐生产 DEFAULT_CONFIG['local_ai']）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LocalAiConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_ai_exe")]
    pub exe_path: String,
    #[serde(default = "d_ai_model")]
    pub model_path: String,
    #[serde(default = "d_ai_mmproj")]
    pub mmproj_path: String,
    #[serde(default = "d_ai_port")]
    pub port: u16,
    #[serde(default = "d_ai_ctx")]
    pub ctx_size: u32,
    #[serde(default = "d_ai_ngl")]
    pub n_gpu_layers: u32,
    #[serde(default = "d_ai_idle")]
    pub idle_timeout_sec: u64,
    #[serde(default = "d_ai_startup")]
    pub startup_timeout_sec: u64,
    #[serde(default = "d_ai_probe")]
    pub probe_interval_sec: f64,
    #[serde(default = "d_ai_signal")]
    pub signal_path: String,
}

impl Default for LocalAiConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_ai_exe() -> String {
    "C:/Tools/llama.cpp/bin/llama-server.exe".into()
}
fn d_ai_model() -> String {
    "C:/Tools/llama.cpp/models/qwen3.5-9b/Qwen3.5-9B-Q5_K_M.gguf".into()
}
fn d_ai_mmproj() -> String {
    "C:/Tools/llama.cpp/models/qwen3.5-9b/mmproj-F16.gguf".into()
}
fn d_ai_port() -> u16 {
    8080
}
fn d_ai_ctx() -> u32 {
    8192
}
fn d_ai_ngl() -> u32 {
    999
}
fn d_ai_idle() -> u64 {
    120
}
fn d_ai_startup() -> u64 {
    120
}
fn d_ai_probe() -> f64 {
    2.0
}
fn d_ai_signal() -> String {
    "C:/Users/Default/Documents/WBOX/local_ai_request.json".into()
}

/// 桌面监控 HUD 配置（逐键对齐生产 desktop_hud 段；运行期覆盖 data/hud.json 暂无）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DesktopHudConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_true")]
    pub show_cpu: bool,
    #[serde(default = "d_true")]
    pub show_gpu: bool,
    #[serde(default = "d_true")]
    pub show_vram: bool,
    #[serde(default = "d_true")]
    pub show_ram: bool,
    #[serde(default)]
    pub show_cpu_freq: bool,
    #[serde(default)]
    pub show_gpu_freq: bool,
    #[serde(default = "d_true")]
    pub pause_in_game: bool,
    #[serde(default = "d_true")]
    pub desktop_only: bool,
    #[serde(default)]
    pub click_through: bool,
    #[serde(default = "d_hud_pos")]
    pub position: String,
    #[serde(default = "d_hud_refresh")]
    pub refresh_ms: u32,
    /// 面板不透明度 0..255（生产 desktop_hud.opacity，默认 215）
    #[serde(default = "d_hud_opacity")]
    pub opacity: u32,
    /// 距工作区边缘的逻辑像素（生产 margin，默认 16）
    #[serde(default = "d_hud_margin")]
    pub margin: i32,
    /// 字号逻辑像素（生产 font_size，默认 14）
    #[serde(default = "d_hud_font")]
    pub font_size: i32,
}

impl Default for DesktopHudConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_hud_pos() -> String {
    "top-right".into()
}
fn d_hud_opacity() -> u32 {
    215
}
fn d_hud_margin() -> i32 {
    16
}
fn d_hud_font() -> i32 {
    14
}
fn d_hud_refresh() -> u32 {
    1000
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(default = "d_grace")]
    pub grace_sec: u64,
    #[serde(default = "d_ace_age")]
    pub ace_age_sec: u64,
    #[serde(default = "d_quiet")]
    pub quiet_sec: u64,
    #[serde(default = "d_cooldown")]
    pub cooldown_sec: u64,
    #[serde(default = "d_tick")]
    pub tick_sec: u64,
    /// 游戏退出后的宽限期秒数（生产 exit_grace_sec，默认 8）
    #[serde(default = "d_exit_grace")]
    pub exit_grace_sec: u64,
    /// 游戏结束提示（生产 notify_game_end）：会话收尾完成时托盘气泡
    #[serde(default)]
    pub notify_game_end: bool,
    #[serde(default = "d_pipe")]
    pub pipe_name: String,
    /// 需要守护联动的游戏进程名（小写）
    #[serde(default = "d_watch")]
    pub watch_exes: Vec<String>,
    /// 插件：小飞机关联
    #[serde(default)]
    pub afterburner: LinkageConf,
    /// 插件：游戏加加联动
    #[serde(default)]
    pub gamepp: LinkageConf,
    /// 插件：空闲关机
    #[serde(default)]
    pub idle_shutdown: IdleShutdownConf,
    /// 插件：弹窗拦截（默认值 = POPUP_DEFAULTS，缺段时回落）
    #[serde(default)]
    pub popup_guard: PopupConf,
    /// 插件：ACE 清理（默认值 = ACE_CLEANUP_DEFAULTS）
    #[serde(default)]
    pub ace_cleanup: AceCleanupConf,
    /// 插件：ACE 限速（默认值 = ACE_THROTTLE_DEFAULTS）
    #[serde(default)]
    pub ace_throttle: AceThrottleConf,
    /// 插件：关机清回收站（默认开，与生产一致）
    #[serde(default)]
    pub shutdown_bin: ShutdownBinConf,
    /// 插件：本地 AI 按需启停
    #[serde(default)]
    pub local_ai: LocalAiConf,
    /// 插件：桌面监控 HUD（默认开，与生产一致）
    #[serde(default)]
    pub desktop_hud: DesktopHudConf,
    /// 游戏库自动识别（生产 game_lib 段：五平台开关 + 重扫周期）
    #[serde(default)]
    pub game_lib: GameLibConf,
    /// 不当游戏处理的进程名（生产 exclude_processes，命中即不触发会话）
    #[serde(default)]
    pub exclude_processes: Vec<String>,
    /// 上次热加载的 mtime（不序列化）
    #[serde(skip)]
    pub last_mtime: Option<SystemTime>,
}

impl Default for Config {
    fn default() -> Self {
        let mut ab = LinkageConf::default();
        ab.enabled = true; // core_defaults: afterburner_enabled=True
        ab.manage_family = true;
        ab.processes = d_rtss();
        let gp = {
            let mut gp = LinkageConf::default();
            gp.enabled = true;
            gp
        };
        Config {
            grace_sec: d_grace(),
            ace_age_sec: d_ace_age(),
            quiet_sec: d_quiet(),
            cooldown_sec: d_cooldown(),
            tick_sec: d_tick(),
            exit_grace_sec: d_exit_grace(),
            notify_game_end: false,
            pipe_name: d_pipe(),
            watch_exes: d_watch(),
            afterburner: ab,
            gamepp: gp,
            idle_shutdown: IdleShutdownConf::default(),
            popup_guard: PopupConf::default(),
            ace_cleanup: AceCleanupConf::default(),
            ace_throttle: AceThrottleConf::default(),
            shutdown_bin: ShutdownBinConf::default(),
            local_ai: LocalAiConf::default(),
            desktop_hud: DesktopHudConf::default(),
            game_lib: GameLibConf::default(),
            exclude_processes: Vec::new(),
            last_mtime: None,
        }
    }
}

/// 游戏库自动识别配置（对齐生产 core_defaults GAME_LIB / config_schema 范围）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GameLibConf {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_rescan_hours")]
    pub rescan_hours: u32,
    #[serde(default = "d_true")]
    pub steam: bool,
    #[serde(default = "d_true")]
    pub epic: bool,
    #[serde(default = "d_true")]
    pub wegame: bool,
    #[serde(default = "d_true")]
    pub gog: bool,
    #[serde(default = "d_true")]
    pub ubisoft: bool,
}

impl Default for GameLibConf {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn d_rescan_hours() -> u32 {
    6
}

impl Config {
    /// 生产键名口径的默认配置（配置校验的回退值来源，也供插件 manifest 设置项取默认值）。
    /// 只读；不改变 Config 结构体布局（插件 DLL 的隐式 ABI 红线）。
    pub fn production_defaults() -> serde_json::Value {
        let c = Config::default();
        serde_json::json!({
            "poll_interval_sec": 2.0,
            "poll_fast_sec": 0.4,
            "allow_unsigned_plugins": false,
            "exit_grace_sec": c.exit_grace_sec,
            "close_wait_sec": c.afterburner.close_wait_sec,
            "rescan_roots_sec": 300,
            "log_max_kb": 512,
            "icon_style": "red",
            "min_game_exe_mb": 0.2,
            "max_scan_depth": 5,
            "afterburner_path": c.afterburner.path,
            "game_processes": [],
            "game_roots": [],
            "exclude_processes": c.exclude_processes,
            "exclude_dir_keywords": [],
            "exclude_name_keywords": [],
            "rtss_processes": c.afterburner.processes,
            "force_close": c.afterburner.force_close,
            "manage_rtss": c.afterburner.manage_family,
            "afterburner_enabled": c.afterburner.enabled,
            "desktop_hud_enabled": c.desktop_hud.enabled,
            "shutdown_bin_enabled": c.shutdown_bin.enabled,
            "local_ai_enabled": c.local_ai.enabled,
            "idle_shutdown_enabled": c.idle_shutdown.enabled,
            "game_lib": {
                "enabled": c.game_lib.enabled, "rescan_hours": c.game_lib.rescan_hours,
                "steam": c.game_lib.steam, "epic": c.game_lib.epic,
                "wegame": c.game_lib.wegame, "gog": c.game_lib.gog,
                "ubisoft": c.game_lib.ubisoft
            },
            "ace_cleanup": {
                "enabled": c.ace_cleanup.enabled, "grace_sec": c.ace_cleanup.grace_sec,
                "min_ace_age_sec": c.ace_cleanup.min_ace_age_sec,
                "quiet_after_update_sec": c.ace_cleanup.quiet_after_update_sec,
                "cooldown_sec": c.ace_cleanup.cooldown_sec,
                "eval_interval_sec": c.ace_cleanup.eval_interval_sec,
                "max_idle_sec": c.ace_cleanup.max_idle_sec,
                "dry_run": c.ace_cleanup.dry_run,
                "ace_processes": c.ace_cleanup.ace_processes,
                "ace_services": c.ace_cleanup.ace_services,
                "blockers": c.ace_cleanup.blockers
            },
            "ace_throttle": {
                "enabled": c.ace_throttle.enabled,
                "processes": c.ace_throttle.processes,
                "update_processes": c.ace_throttle.update_processes,
                "delay_sec": c.ace_throttle.delay_sec,
                "io_priority": c.ace_throttle.io_priority,
                "affinity_last_core": c.ace_throttle.affinity_last_core
            },
            "popup_guard": {
                "enabled": c.popup_guard.enabled, "watch_sec": c.popup_guard.watch_sec,
                "scan_interval_sec": c.popup_guard.scan_interval_sec,
                "early_close_enabled": c.popup_guard.early_close_enabled,
                "early_max_tries": c.popup_guard.early_max_tries,
                "kill_tree": c.popup_guard.kill_tree,
                "process_names": c.popup_guard.process_names,
                "path_hints": c.popup_guard.path_hints,
                "title_keywords": c.popup_guard.title_keywords,
                "path_keywords": c.popup_guard.path_keywords,
                "protect_names": c.popup_guard.protect_names,
                "log_all_new": c.popup_guard.log_all_new,
                "observe_only": c.popup_guard.observe_only
            },
            "afterburner": {
                "enabled": c.afterburner.enabled, "path": c.afterburner.path,
                "args": c.afterburner.args, "processes": c.afterburner.processes,
                "manage_family": c.afterburner.manage_family,
                "force_close": c.afterburner.force_close,
                "close_wait_sec": c.afterburner.close_wait_sec,
                "relaunch_sec": c.afterburner.relaunch_sec
            },
            "gamepp": {
                "enabled": c.gamepp.enabled, "path": c.gamepp.path,
                "args": c.gamepp.args, "manage_children": c.gamepp.manage_family,
                "force_close": c.gamepp.force_close,
                "close_wait_sec": c.gamepp.close_wait_sec
            },
            "desktop_hud": {
                "enabled": c.desktop_hud.enabled,
                "show_cpu": c.desktop_hud.show_cpu, "show_gpu": c.desktop_hud.show_gpu,
                "show_vram": c.desktop_hud.show_vram, "show_ram": c.desktop_hud.show_ram,
                "show_cpu_freq": c.desktop_hud.show_cpu_freq,
                "show_gpu_freq": c.desktop_hud.show_gpu_freq,
                "pause_in_game": c.desktop_hud.pause_in_game,
                "desktop_only": c.desktop_hud.desktop_only,
                "click_through": c.desktop_hud.click_through,
                "position": c.desktop_hud.position,
                "refresh_ms": c.desktop_hud.refresh_ms,
                "opacity": c.desktop_hud.opacity,
                "margin": c.desktop_hud.margin,
                "font_size": c.desktop_hud.font_size,
                "x": 0, "y": 0
            },
            "shutdown_bin": {
                "enabled": c.shutdown_bin.enabled, "max_wait_sec": c.shutdown_bin.max_wait_sec
            },
            "local_ai": {
                "enabled": c.local_ai.enabled, "exe_path": c.local_ai.exe_path,
                "model_path": c.local_ai.model_path, "mmproj_path": c.local_ai.mmproj_path,
                "port": c.local_ai.port, "ctx_size": c.local_ai.ctx_size,
                "n_gpu_layers": c.local_ai.n_gpu_layers,
                "idle_timeout_sec": c.local_ai.idle_timeout_sec,
                "startup_timeout_sec": c.local_ai.startup_timeout_sec,
                "probe_interval_sec": c.local_ai.probe_interval_sec,
                "signal_path": c.local_ai.signal_path
            },
            "idle_shutdown": {
                "enabled": c.idle_shutdown.enabled, "window": c.idle_shutdown.window,
                "idle_min": c.idle_shutdown.idle_minutes,
                "grace_sec": c.idle_shutdown.countdown_sec,
                "probe_processes": c.idle_shutdown.probe_processes,
                "require_activity": c.idle_shutdown.require_activity,
                "require_idle_input": c.idle_shutdown.require_idle_input,
                "watch_workbuddy": c.idle_shutdown.watch_workbuddy,
                "watch_qoder": c.idle_shutdown.watch_qoder,
                "watch_doubao": c.idle_shutdown.watch_doubao,
                "nas_shutdown": c.idle_shutdown.nas_shutdown,
                "dry_run": c.idle_shutdown.dry_run,
                "poll_sec": c.idle_shutdown.poll_sec,
                "cpu_max": c.idle_shutdown.cpu_max,
                "nas_helper": c.idle_shutdown.nas_helper,
                "shutdown_reason": c.idle_shutdown.shutdown_reason
            },
            "watch_exes": c.watch_exes,
            "pipe_name": c.pipe_name,
            "tick_sec": c.tick_sec,
            "grace_sec": c.grace_sec,
            "ace_age_sec": c.ace_age_sec,
            "quiet_sec": c.quiet_sec,
            "cooldown_sec": c.cooldown_sec,
            "notify_game_end": c.notify_game_end,
            "ab_relaunch_sec": c.afterburner.relaunch_sec
        })
    }

    /// 按 id 取联动配置（未知 id 归 afterburner，调用方不会用到）
    pub fn linkage(&self, id: &str) -> &LinkageConf {
        if id == "gamepp" {
            &self.gamepp
        } else {
            &self.afterburner
        }
    }

    /// 让同一份 config.json 既能被生产 Python 读，也能被 Rust 守护读：
    /// 把生产的顶层键映射到 Rust 内部嵌套键（GUI 写生产键，这里做兼容层）。
    fn normalize(mut v: serde_json::Value) -> serde_json::Value {
        use serde_json::{Map, Value};
        fn obj<'a>(root: &'a mut Value, key: &str) -> &'a mut Value {
            if !root.is_object() { *root = Value::Object(Map::new()); }
            let m = root.as_object_mut().unwrap();
            m.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
            m.get_mut(key).unwrap()
        }
        fn take_to(v: &mut Value, from: &str, to_obj: &str, to_key: &str) {
            if let Some(x) = v.as_object_mut().and_then(|m| m.remove(from)) {
                let dst = obj(v, to_obj);
                if !dst.is_object() { *dst = Value::Object(Map::new()); }
                dst.as_object_mut().unwrap().insert(to_key.to_string(), x);
            }
        }
        for (from, objname, to) in [
            ("afterburner_enabled", "afterburner", "enabled"),
            ("afterburner_path", "afterburner", "path"),
            ("rtss_processes", "afterburner", "processes"),
            ("manage_rtss", "afterburner", "manage_family"),
            ("force_close", "afterburner", "force_close"),
            ("close_wait_sec", "afterburner", "close_wait_sec"),
            ("ab_relaunch_sec", "afterburner", "relaunch_sec"),
            ("desktop_hud_enabled", "desktop_hud", "enabled"),
            ("shutdown_bin_enabled", "shutdown_bin", "enabled"),
            ("local_ai_enabled", "local_ai", "enabled"),
            ("idle_shutdown_enabled", "idle_shutdown", "enabled"),
        ] { take_to(&mut v, from, objname, to); }
        // 嵌套键的产品名 → Rust 内部名
        if v.get("gamepp").and_then(|g| g.get("manage_children")).is_some() {
            let x = v["gamepp"]["manage_children"].clone();
            obj(&mut v, "gamepp").as_object_mut().unwrap().remove("manage_children");
            obj(&mut v, "gamepp").as_object_mut().unwrap().insert("manage_family".into(), x);
        }
        for from in ["idle_min", "grace_sec"] {
            let to = if from == "idle_min" { "idle_minutes" } else { "countdown_sec" };
            if let Some(x) = v.get("idle_shutdown").and_then(|g| g.get(from)).cloned() {
                let d = obj(&mut v, "idle_shutdown");
                d.as_object_mut().unwrap().insert(to.to_string(), x.clone());
                d.as_object_mut().unwrap().remove(from);
            }
        }
        v
    }

    fn parse_text(text: &str) -> Result<Config, String> {
        Self::parse_text_checked(text).map(|(c, _)| c)
    }

    /// 读取配置并做 schema 校验：返回 (配置, 问题列表)。校验只修正值、不删未知键。
    pub fn parse_text_checked(
        text: &str,
    ) -> Result<(Config, Vec<crate::config_schema::Issue>), String> {
        let mut v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let defaults = Self::production_defaults();
        let issues = crate::config_schema::validate(&mut v, &defaults);
        let cfg = serde_json::from_value(Self::normalize(v)).map_err(|e| e.to_string())?;
        Ok((cfg, issues))
    }

    /// 保守回退：禁用会修改系统/结束进程/关机/启动外部程序的可选插件。
    /// 只改运行期值，不写回配置，不改 Config 结构体布局（ABI 冻结）。
    pub fn disable_destructive_plugins_for_fallback(&mut self) {
        self.afterburner.enabled = false;
        self.gamepp.enabled = false;
        self.idle_shutdown.enabled = false;
        self.idle_shutdown.dry_run = true;
        self.popup_guard.enabled = false;
        self.popup_guard.observe_only = true;
        self.ace_cleanup.enabled = false;
        self.ace_cleanup.dry_run = true;
        self.ace_throttle.enabled = false;
        self.shutdown_bin.enabled = false;
        self.local_ai.enabled = false;
    }

    /// 保守默认配置：系统缺省值 + 禁用破坏性/系统修改插件。
    pub fn conservative_fallback() -> Self {
        let mut cfg = Config::default();
        cfg.disable_destructive_plugins_for_fallback();
        cfg
    }

    /// 守护启动专用加载：配置缺失/读取失败/解析损坏时回退保守配置并返回显著错误；
    /// 配置可读但存在 schema 修复项时，同样保守禁用破坏性插件。
    /// 本函数只读配置文件，绝不把默认值回写覆盖用户配置。
    pub fn load_for_daemon(
        path: &Path,
    ) -> (Config, Vec<crate::config_schema::Issue>, Option<String>) {
        match Self::load_checked(path) {
            Ok((mut cfg, issues)) => {
                if !issues.is_empty() {
                    cfg.disable_destructive_plugins_for_fallback();
                }
                (cfg, issues, None)
            }
            Err(e) => {
                let cfg = Self::conservative_fallback();
                let issue = crate::config_schema::Issue {
                    path: "config.json".to_string(),
                    got: serde_json::Value::String(e.clone()),
                    value: serde_json::Value::String("conservative_fallback".to_string()),
                    why: "配置读取/解析失败，已回退保守默认并禁用破坏性插件".to_string(),
                };
                (cfg, vec![issue], Some(e))
            }
        }
    }

    pub fn load_checked(
        path: &Path,
    ) -> Result<(Config, Vec<crate::config_schema::Issue>), String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let (cfg, issues) = Self::parse_text_checked(&text)?;
        Ok((
            Config { last_mtime: Self::mtime_of(path), ..cfg },
            issues,
        ))
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let cfg = Self::parse_text(&text)?;
        Ok(Config { last_mtime: Self::mtime_of(path), ..cfg })
    }

    /// mtime 变了才重读；文件不存在/解析失败保持原值（与 WBOX 热加载语义一致）
    pub fn reload_if_changed(&mut self, path: &Path) -> bool {
        self.reload_if_changed_checked(path).is_some()
    }

    /// 同 reload_if_changed，但把配置校验问题带回给调用方（用于日志/config_issues.json）。
    /// 返回 None 表示文件未变或读取/解析失败（保持原配置）。
    pub fn reload_if_changed_checked(
        &mut self,
        path: &Path,
    ) -> Option<Vec<crate::config_schema::Issue>> {
        let mtime = match Self::mtime_of(path) {
            Some(t) => t,
            None => return None,
        };
        let changed = self.last_mtime.map(|old| old != mtime).unwrap_or(true);
        if !changed {
            return None;
        }
        match std::fs::read_to_string(path) {
            Ok(text) => match Self::parse_text_checked(&text) {
                Ok((cfg, issues)) => {
                    *self = cfg;
                    self.last_mtime = Some(mtime);
                    Some(issues)
                }
                // 解析失败保持原配置且不覆盖 last_mtime，下拍允许自动重试
                Err(_) => None,
            },
            Err(_) => None,
        }
    }

    /// 无条件重读并校验（守护收到命名管道配置补丁命令后主动刷新用；
    /// 避免文件系统 mtime 粒度导致刚写入的配置未被热加载看到）。
    pub fn reload_now_checked(
        &mut self,
        path: &Path,
    ) -> Option<Vec<crate::config_schema::Issue>> {
        let mtime = Self::mtime_of(path);
        let text = std::fs::read_to_string(path).ok()?;
        match Self::parse_text_checked(&text) {
            Ok((cfg, issues)) => {
                *self = cfg;
                self.last_mtime = mtime;
                Some(issues)
            }
            Err(_) => None,
        }
    }

    fn mtime_of(path: &Path) -> Option<SystemTime> {
        std::fs::metadata(path).and_then(|m| m.modified()).ok()
    }

    #[allow(dead_code)]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }
}

/// P2-4：只读扩展键查询（原始 JSON），不向 Config 结构体加字段，保持 ABI 布局冻结。
pub fn read_config_extension_str(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get(key).and_then(|x| x.as_str()).map(String::from)
}

/// P2-4：只读扩展键查询（原始 JSON u64）；文件/JSON/key/类型缺失返回 None。
pub fn read_config_extension_u64(path: &Path, key: &str) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get(key).and_then(|x| x.as_u64())
}

/// `config.json` 顶层高风险的未签名插件开关键名（扩展键，不进 Config 结构体布局）。
pub const ALLOW_UNSIGNED_PLUGINS_KEY: &str = "allow_unsigned_plugins";

/// 只读解析 `allow_unsigned_plugins`：默认 false；仅配置 JSON 合法、无任何 schema 修复项
/// 且顶层键为显式 JSON 布尔 true 时返回 true；非法类型/保守回退/损坏配置一律 false。
pub fn allow_unsigned_plugins_from_file(path: &Path) -> bool {
    match load_config_raw_validated(path) {
        Ok((root, issues)) if issues.is_empty() => root
            .get(ALLOW_UNSIGNED_PLUGINS_KEY)
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        _ => false,
    }
}

/// 沙箱/常驻实例互斥键：非空时互斥量名加后缀；缺失/坏 JSON/非字符串 → 空串。
pub fn instance_key_from_file(path: &Path) -> String {
    read_config_extension_str(path, "instance_key").unwrap_or_default()
}

/// 事件日志上限（KB）：文件读不到/坏 JSON → None；合法 JSON 缺键用默认值，再钳制到范围。
pub fn log_max_kb_from_file(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let kb = v
        .get("log_max_kb")
        .and_then(|x| x.as_u64())
        .unwrap_or(crate::events::LOG_MAX_KB_DEFAULT);
    Some(kb.clamp(crate::events::LOG_MAX_KB_MIN, crate::events::LOG_MAX_KB_MAX))
}

/// 受控配置补丁落盘结果：返回校验修正后的完整 JSON 与问题列表。
#[derive(Debug, Clone)]
pub struct ConfigPatchOutcome {
    pub config: serde_json::Value,
    pub issues: Vec<crate::config_schema::Issue>,
}

/// SystemTime 秒 → UTC ISO-8601（config_issues.json 的 checked_at，避免引入日期库）。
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
    if m <= 2 {
        y += 1;
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 读取原始 config.json：顶层必须是对象；文件不存在返回空对象；
/// 损坏/非对象/读取失败一律 fail-closed 报错，调用方不得覆盖原文件。
pub fn read_config_raw(path: &Path) -> Result<serde_json::Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let v: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("config.json 解析失败: {}", e))?;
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

/// 统一按 config_schema 校验并修正配置值（在线守护与离线受控写共用同一规则）。
pub fn validate_config_value(root: &mut serde_json::Value) -> Vec<crate::config_schema::Issue> {
    let defaults = Config::production_defaults();
    crate::config_schema::validate(root, &defaults)
}

/// 读取原始配置并按同一 schema 口径校验（守护 config_get 使用）。
pub fn load_config_raw_validated(
    path: &Path,
) -> Result<(serde_json::Value, Vec<crate::config_schema::Issue>), String> {
    let mut root = read_config_raw(path)?;
    let issues = validate_config_value(&mut root);
    Ok((root, issues))
}

/// 按路径写入 JSON（中间节点非对象时重建为对象），保留其它未知键。
pub fn set_config_path(root: &mut serde_json::Value, path: &[String], value: serde_json::Value) {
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

fn validate_patch_path(path: &[String]) -> Result<(), String> {
    if path.is_empty() {
        return Err("config_patch path 不能为空".into());
    }
    for seg in path {
        if seg.is_empty() || seg.contains('\0') {
            return Err("config_patch path 含非法键".into());
        }
    }
    Ok(())
}

/// 写入/清理 config_issues.json（与守护诊断同格式；原子写）。
pub fn write_config_issues_file(
    path: &Path,
    issues: &[crate::config_schema::Issue],
    app_version: &str,
) -> Result<(), String> {
    if issues.is_empty() {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        };
    }
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = serde_json::json!({
        "version": app_version,
        "checked_at": iso_utc(now),
        "items": issues
    });
    let text = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    crate::win_util::atomic_write_bytes(path, text.as_bytes())
}

/// 受控配置补丁核心服务：保留未知键 → 按 config_schema 校验修正 → 原子落盘
/// → 把 Issue 写入同目录 config_issues.json。在线守护与面板离线回退统一走这里。
pub fn apply_config_patch(
    path: &Path,
    items: &[(Vec<String>, serde_json::Value)],
    app_version: &str,
) -> Result<ConfigPatchOutcome, String> {
    for (key_path, _) in items {
        validate_patch_path(key_path)?;
    }
    let mut root = read_config_raw(path)?;
    for (key_path, value) in items {
        set_config_path(&mut root, key_path, value.clone());
    }
    let issues = validate_config_value(&mut root);
    let text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    crate::win_util::atomic_write_bytes(path, text.as_bytes())?;
    // 诊断旁路文件落盘失败不推翻已成功原子写入的配置。
    let _ = write_config_issues_file(&path.with_file_name("config_issues.json"), &issues, app_version);
    Ok(ConfigPatchOutcome { config: root, issues })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_wbox() {
        let c = Config::default();
        assert_eq!(c.grace_sec, 180);
        assert_eq!(c.ace_age_sec, 300);
        assert_eq!(c.quiet_sec, 30);
        assert_eq!(c.cooldown_sec, 600);
        assert_eq!(c.tick_sec, 60);
        assert!(c.watch_exes.contains(&"crossfire.exe".to_string()));
    }

    /// idle_shutdown v1.3.0：监控名单新增 反重力/dsh/Orca（含 dsh 的 CUA 工作进程
    /// 与 WorkBuddy 桌面主程序），豆包工作移除。名单是值不是布局，ABI 不受影响。
    #[test]
    fn probe_defaults_v130_cover_new_apps_and_drop_doubao() {
        let c = Config::default();
        let p = &c.idle_shutdown.probe_processes;
        for want in [
            "workbuddy.exe",
            "WorkBuddy-app.exe",
            "qoder.exe",
            "Antigravity.exe",
            "DeepSeek Harness.exe",
            "dsh-cua-windows.exe",
            "Orca.exe",
            "python.exe",
            "pythonw.exe",
        ] {
            assert!(p.iter().any(|x| x.eq_ignore_ascii_case(want)), "缺 {}", want);
        }
        assert!(!p.iter().any(|x| x.eq_ignore_ascii_case("doubaowork.exe")), "豆包工作必须已移除");
        assert_eq!(p.len(), 9);
    }

    #[test]
    fn partial_json_uses_defaults() {
        let c: Config = serde_json::from_str("{\"grace_sec\": 5}").unwrap();
        assert_eq!(c.grace_sec, 5);
        assert_eq!(c.tick_sec, 60);
    }

    #[test]
    fn production_keys_are_normalized() {
        let text = r#"{
            "afterburner_enabled": false,
            "afterburner_path": "C:/ab.exe",
            "manage_rtss": false,
            "close_wait_sec": 9,
            "ab_relaunch_sec": 0,
            "desktop_hud_enabled": true,
            "desktop_hud": {"show_cpu_freq": true, "warn_percent": 70, "hide_in_game": true},
            "gamepp": {"manage_children": true},
            "idle_shutdown_enabled": false,
            "idle_shutdown": {"idle_min": 5, "grace_sec": 30, "nas_shutdown": true}
        }"#;
        let c = Config::parse_text(text).unwrap();
        assert!(!c.afterburner.enabled);
        assert_eq!(c.afterburner.path, "C:/ab.exe");
        assert!(!c.afterburner.manage_family);
        assert_eq!(c.afterburner.close_wait_sec, 9);
        assert_eq!(c.afterburner.relaunch_sec, 0);
        assert!(c.desktop_hud.enabled);
        assert!(c.desktop_hud.show_cpu_freq);
        assert!(c.gamepp.manage_family);
        assert!(!c.idle_shutdown.enabled);
        assert_eq!(c.idle_shutdown.idle_minutes, 5);
        assert_eq!(c.idle_shutdown.countdown_sec, 30);
        assert!(c.idle_shutdown.nas_shutdown);
    }

    /// v0.9.5：配置迁移 golden 快照。生产键映射一旦漂移（如历史 refresh_sec 顺序 bug）
    /// 快照会直接 diff 出来，比逐字段断言更能防回归。
    #[test]
    fn snapshot_production_config_migration() {
        let text = r#"{
            "afterburner_enabled": false,
            "afterburner_path": "C:/ab.exe",
            "rtss_processes": ["custom.exe"],
            "manage_rtss": false,
            "force_close": true,
            "close_wait_sec": 9,
            "ab_relaunch_sec": 0,
            "desktop_hud_enabled": true,
            "shutdown_bin_enabled": false,
            "local_ai_enabled": true,
            "idle_shutdown_enabled": false,
            "gamepp": {"manage_children": true, "path": "C:/gp.exe"},
            "desktop_hud": {"show_cpu_freq": true, "warn_percent": 70},
            "idle_shutdown": {"idle_min": 5, "grace_sec": 30, "nas_shutdown": true},
            "grace_sec": 42,
            "notify_game_end": true
        }"#;
        let cfg = Config::parse_text(text).unwrap();
        // to_json 是面板/守护实际序列化入口，锁它等于锁迁移后完整字段集
        insta::assert_snapshot!("config_migration", cfg.to_json());
    }

    /// 最小配置走完全部 default 的快照：默认值被无意改动时立刻暴露
    #[test]
    fn snapshot_default_config() {
        let cfg = Config::parse_text("{}").unwrap();
        insta::assert_snapshot!("config_defaults", cfg.to_json());
    }

    #[test]
    fn reload_hot_only_on_mtime_change() {
        let dir = std::env::temp_dir().join("wbox-rs-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, "{\"grace_sec\": 10}").unwrap();
        let mut c = Config::load(&p).unwrap();
        assert_eq!(c.grace_sec, 10);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&p, "{\"grace_sec\": 20}").unwrap();
        assert!(c.reload_if_changed(&p));
        assert_eq!(c.grace_sec, 20);
        // 未变更：不重读
        assert!(!c.reload_if_changed(&p));
    }

    #[test]
    fn reload_recovers_after_transient_corrupt_json() {
        let dir = std::env::temp_dir().join(format!("wbox-cfg-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, "{\"grace_sec\": 10}").unwrap();
        let mut c = Config::load(&p).unwrap();
        assert_eq!(c.grace_sec, 10);
        // 写入半截损坏 JSON，等待 mtime 变化
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&p, "{\"grace_sec\":").unwrap();
        assert!(!c.reload_if_changed(&p), "损坏 JSON 应保持原值并返回 false");
        assert_eq!(c.grace_sec, 10);
        // 同 mtime 或后续恢复为合法 JSON 后，必须能成功重加载（不能被 last_mtime 锁死）
        std::fs::write(&p, "{\"grace_sec\": 44}").unwrap();
        assert!(c.reload_if_changed(&p), "恢复有效 JSON 后必须重试成功");
        assert_eq!(c.grace_sec, 44);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readonly_extension_keys_parse_without_config_layout_change() {
        let dir = std::env::temp_dir().join(format!("wbox-cfg-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, r#"{"instance_key":"sandbox-1","log_max_kb":999999}"#).unwrap();
        assert_eq!(instance_key_from_file(&p), "sandbox-1");
        assert_eq!(read_config_extension_str(&p, "instance_key").as_deref(), Some("sandbox-1"));
        assert_eq!(read_config_extension_u64(&p, "log_max_kb"), Some(999999));
        assert_eq!(log_max_kb_from_file(&p), Some(8192));
        std::fs::write(&p, r#"{"instance_key":123}"#).unwrap();
        assert_eq!(instance_key_from_file(&p), "");
        assert_eq!(log_max_kb_from_file(&p), Some(512));
        std::fs::write(&p, "{broken").unwrap();
        assert_eq!(instance_key_from_file(&p), "");
        assert_eq!(log_max_kb_from_file(&p), None);
        assert_eq!(read_config_extension_str(&dir.join("missing.json"), "instance_key"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_shutdown_default_single_source_and_conservative() {
        let def = Config::default().idle_shutdown;
        assert!(!def.enabled, "IdleShutdownConf 缺省必须关闭");
        let empty = Config::parse_text("{}").unwrap().idle_shutdown;
        let partial = Config::parse_text(r#"{"idle_shutdown":{}}"#).unwrap().idle_shutdown;
        let v_def = serde_json::to_value(&def).unwrap();
        assert_eq!(v_def, serde_json::to_value(&empty).unwrap(), "缺段与 Default 必须一致");
        assert_eq!(v_def, serde_json::to_value(&partial).unwrap(), "缺键与 Default 必须一致");
        assert!(!empty.enabled && !partial.enabled);
    }

    #[test]
    fn conservative_fallback_disables_destructive_plugins() {
        let mut c = Config::default();
        c.disable_destructive_plugins_for_fallback();
        assert!(!c.afterburner.enabled, "afterburner 必须禁用");
        assert!(!c.gamepp.enabled, "gamepp 必须禁用");
        assert!(!c.popup_guard.enabled && c.popup_guard.observe_only, "popup 必须禁用并只读");
        assert!(!c.ace_cleanup.enabled && c.ace_cleanup.dry_run, "ace_cleanup 必须禁用+dry_run");
        assert!(!c.ace_throttle.enabled, "ace_throttle 必须禁用");
        assert!(!c.shutdown_bin.enabled, "shutdown_bin 必须禁用");
        assert!(!c.local_ai.enabled, "local_ai 必须禁用");
        assert!(!c.idle_shutdown.enabled && c.idle_shutdown.dry_run, "idle_shutdown 必须禁用+dry_run");
        let fb = Config::conservative_fallback();
        assert!(!fb.afterburner.enabled && !fb.gamepp.enabled && !fb.popup_guard.enabled);
        assert!(!fb.ace_cleanup.enabled && fb.ace_cleanup.dry_run);
        assert!(!fb.ace_throttle.enabled && !fb.shutdown_bin.enabled && !fb.local_ai.enabled);
        assert!(!fb.idle_shutdown.enabled && fb.idle_shutdown.dry_run);
        assert!(!Config::production_defaults()["idle_shutdown_enabled"].as_bool().unwrap());
    }

    #[test]
    fn partial_config_missing_keys_do_not_enable_idle_or_rewrite_file() {
        let dir = std::env::temp_dir().join(format!("wbox-cfg-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        // 缺 idle_shutdown 整段：缺省必须关闭（修复三处矛盾）
        std::fs::write(&p, r#"{"grace_sec":8}"#).unwrap();
        let before = std::fs::read(&p).unwrap();
        let (c1, issues1, err1) = Config::load_for_daemon(&p);
        assert!(err1.is_none() && issues1.is_empty());
        assert_eq!(c1.grace_sec, 8);
        assert!(!c1.idle_shutdown.enabled, "缺失 idle_shutdown 段必须默认关闭");
        assert_eq!(std::fs::read(&p).unwrap(), before, "加载缺键配置不得回写文件");
        // 显式开启 idle_shutdown（缺键用 serde 缺省）：保留用户显式开关
        std::fs::write(&p, r#"{"idle_shutdown":{"enabled":true}}"#).unwrap();
        let before = std::fs::read(&p).unwrap();
        let (c2, issues2, err2) = Config::load_for_daemon(&p);
        assert!(err2.is_none() && issues2.is_empty());
        assert!(c2.idle_shutdown.enabled, "显式 enabled=true 必须保留");
        assert!(!c2.idle_shutdown.dry_run, "缺 dry_run 按键缺省值 false");
        assert_eq!(std::fs::read(&p).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allow_unsigned_plugins_accessor_strict_and_conservative_fallback() {
        let dir = std::env::temp_dir().join(format!("wbox-cfg-allow-unsigned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        assert!(!allow_unsigned_plugins_from_file(&p), "文件缺失默认 false");
        assert_eq!(Config::production_defaults()["allow_unsigned_plugins"], false);
        for bad in [
            r#"{"allow_unsigned_plugins":"true"}"#,
            r#"{"allow_unsigned_plugins":1}"#,
            r#"{"allow_unsigned_plugins":null}"#,
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(!allow_unsigned_plugins_from_file(&p), "非法类型必须 false: {bad}");
        }
        std::fs::write(&p, r#"{"allow_unsigned_plugins":true}"#).unwrap();
        assert!(allow_unsigned_plugins_from_file(&p), "显式 true 且无修复项才允许");
        // 任意 schema 修复项触发保守回退 → 强制 false
        std::fs::write(&p, r#"{"allow_unsigned_plugins":true,"afterburner_enabled":"bad"}"#).unwrap();
        assert!(!allow_unsigned_plugins_from_file(&p), "存在 schema 修复项必须保守回退 false");
        std::fs::write(&p, "{broken").unwrap();
        assert!(!allow_unsigned_plugins_from_file(&p), "损坏 JSON 必须 false");
        // config_patch 写非法类型：落盘值回退 false 并记录 Issue
        std::fs::write(&p, r#"{"allow_unsigned_plugins":false}"#).unwrap();
        let out = apply_config_patch(
            &p,
            &[(vec!["allow_unsigned_plugins".to_string()], serde_json::json!("true"))],
            "test",
        )
        .unwrap();
        assert_eq!(out.config["allow_unsigned_plugins"], false);
        assert!(out.issues.iter().any(|i| i.path == "allow_unsigned_plugins"));
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(disk["allow_unsigned_plugins"], false);
        // 合法显式 true 可通过受控补丁写回
        let out2 = apply_config_patch(
            &p,
            &[(vec!["allow_unsigned_plugins".to_string()], serde_json::json!(true))],
            "test",
        )
        .unwrap();
        assert_eq!(out2.config["allow_unsigned_plugins"], true);
        assert!(out2.issues.is_empty());
        assert!(allow_unsigned_plugins_from_file(&p));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_load_conservative_fallback_and_no_writeback() {
        let dir = std::env::temp_dir().join(format!("wbox-cfg-safe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");

        // 1) 配置缺失：保守默认，且不创建/改写文件
        let (c1, issues1, err1) = Config::load_for_daemon(&p);
        assert!(err1.is_some() && !issues1.is_empty());
        assert!(!p.exists(), "缺失配置不得写出默认文件");
        assert!(!c1.afterburner.enabled && !c1.gamepp.enabled && !c1.popup_guard.enabled);
        assert!(!c1.ace_cleanup.enabled && c1.ace_cleanup.dry_run);
        assert!(!c1.ace_throttle.enabled && !c1.shutdown_bin.enabled && !c1.local_ai.enabled);
        assert!(!c1.idle_shutdown.enabled && c1.idle_shutdown.dry_run);

        // 2) 损坏 JSON：保守默认，原文件字节不变
        let bad = b"{\"idle_shutdown_enabled\": true, broken";
        std::fs::write(&p, bad).unwrap();
        let before = std::fs::read(&p).unwrap();
        let (c2, issues2, err2) = Config::load_for_daemon(&p);
        assert!(err2.is_some() && !issues2.is_empty());
        assert_eq!(std::fs::read(&p).unwrap(), before, "损坏配置不得被改写");
        assert!(!c2.idle_shutdown.enabled && c2.idle_shutdown.dry_run && !c2.ace_cleanup.enabled);

        // 3) 合法且显式开启的既有配置：保持用户语义，不被默认值覆盖也不回写
        let good = r#"{"afterburner_enabled":true,"idle_shutdown_enabled":true,"ace_cleanup":{"enabled":true,"dry_run":false},"shutdown_bin_enabled":true,"popup_guard":{"enabled":true},"ace_throttle":{"enabled":true},"local_ai_enabled":true}"#;
        std::fs::write(&p, good).unwrap();
        let before = std::fs::read(&p).unwrap();
        let (c3, issues3, err3) = Config::load_for_daemon(&p);
        assert!(err3.is_none());
        assert!(c3.afterburner.enabled && c3.idle_shutdown.enabled);
        assert!(c3.ace_cleanup.enabled && !c3.ace_cleanup.dry_run);
        assert!(c3.shutdown_bin.enabled && c3.popup_guard.enabled && c3.ace_throttle.enabled && c3.local_ai.enabled);
        assert!(issues3.is_empty(), "显式合法配置不应产生修复项: {:?}", issues3);
        assert_eq!(std::fs::read(&p).unwrap(), before, "合法用户配置不得被回写");

        // 4) 合法但存在 schema 修复项：保守禁用破坏性插件，原文件字节不变
        let repaired = r#"{"grace_sec":5,"idle_shutdown_enabled":true,"ace_cleanup":{"enabled":true,"dry_run":false},"afterburner_enabled":"bad"}"#;
        std::fs::write(&p, repaired).unwrap();
        let before = std::fs::read(&p).unwrap();
        let (c4, issues4, err4) = Config::load_for_daemon(&p);
        assert!(err4.is_none() && !issues4.is_empty());
        assert!(!c4.idle_shutdown.enabled && c4.idle_shutdown.dry_run);
        assert!(!c4.ace_cleanup.enabled && c4.ace_cleanup.dry_run);
        assert_eq!(std::fs::read(&p).unwrap(), before, "校验修复不得写回用户配置");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ── Config 布局冻结哨兵（v0.9.13 起，§15）────────────────────
// Config 以 &Config 跨 DLL 传给插件 on_config：布局是隐式 ABI 契约
// （v0.9.12 事故：中间加字段 → dist 插件 DLL 旧偏移读到垃圾 → 6.7PB
// 分配 fail-fast）。repr(Rust) 会自动重排字段——加任意字段都可能让
// 全部偏移位移。下列期望值为手写冻结值（字段名+顺序+偏移+总大小），
// 布局一改本测试必红。
#[cfg(test)]
mod layout_freeze {
    use super::Config;
    use std::mem::{offset_of, size_of};

    const ABILAY_MSG: &str = "Config 布局变了！改 Config 布局需 bump ABI_VERSION 或重建全部 8 个插件 DLL（见 INSTALLER-PLAN.md §15「Config 布局冻结与 ABI 升级流程」），或撤销本次布局改动";

    /// 手写冻结值（v0.9.13，rustc 1.100.0，x86_64-windows-gnu）：
    /// (字段名, 期望偏移)。顺序 = 本表的顺序。
    /// v0.9.14 修正：P4 版本漏登 ace_throttle@656（哨兵自红），实测偏移补登；
    /// 其余 20 字段偏移与 v0.9.13 冻结值逐项一致，dist DLL ABI 不变。
    const EXPECTED: &[(&str, usize)] = &[
        ("pipe_name", 0),
        ("watch_exes", 24),
        ("afterburner", 48),
        ("gamepp", 144),
        ("idle_shutdown", 240),
        ("popup_guard", 376),
        ("ace_cleanup", 528),
        ("ace_throttle", 656),
        ("local_ai", 720),
        ("desktop_hud", 856),
        ("exclude_processes", 912),
        ("shutdown_bin", 936),
        ("grace_sec", 944),
        ("ace_age_sec", 952),
        ("quiet_sec", 960),
        ("cooldown_sec", 968),
        ("tick_sec", 976),
        ("exit_grace_sec", 984),
        ("last_mtime", 992),
        ("game_lib", 1004),
        ("notify_game_end", 1016),
    ];
    const EXPECTED_SIZE: usize = 1024;

    #[test]
    fn config_layout_frozen() {
        // 实际偏移按声明顺序列出；与冻结表逐项核对
        let actual: Vec<(&str, usize)> = vec![
            ("grace_sec", offset_of!(Config, grace_sec)),
            ("ace_age_sec", offset_of!(Config, ace_age_sec)),
            ("quiet_sec", offset_of!(Config, quiet_sec)),
            ("cooldown_sec", offset_of!(Config, cooldown_sec)),
            ("tick_sec", offset_of!(Config, tick_sec)),
            ("exit_grace_sec", offset_of!(Config, exit_grace_sec)),
            ("notify_game_end", offset_of!(Config, notify_game_end)),
            ("pipe_name", offset_of!(Config, pipe_name)),
            ("watch_exes", offset_of!(Config, watch_exes)),
            ("afterburner", offset_of!(Config, afterburner)),
            ("gamepp", offset_of!(Config, gamepp)),
            ("idle_shutdown", offset_of!(Config, idle_shutdown)),
            ("popup_guard", offset_of!(Config, popup_guard)),
            ("ace_cleanup", offset_of!(Config, ace_cleanup)),
            ("ace_throttle", offset_of!(Config, ace_throttle)),
            ("shutdown_bin", offset_of!(Config, shutdown_bin)),
            ("local_ai", offset_of!(Config, local_ai)),
            ("desktop_hud", offset_of!(Config, desktop_hud)),
            ("game_lib", offset_of!(Config, game_lib)),
            ("exclude_processes", offset_of!(Config, exclude_processes)),
            ("last_mtime", offset_of!(Config, last_mtime)),
        ];
        // 字段集合必须完全一致（顺序无关先对集合）
        let want: std::collections::BTreeSet<&str> =
            EXPECTED.iter().map(|(n, _)| *n).collect();
        let got: std::collections::BTreeSet<&str> =
            actual.iter().map(|(n, _)| *n).collect();
        assert_eq!(got, want, "字段增删：{}", ABILAY_MSG);
        // 逐字段偏移核对
        for (name, off) in &actual {
            let want = EXPECTED.iter().find(|(n, _)| n == name)
                .map(|(_, o)| *o)
                .unwrap_or_else(|| panic!("字段 {} 未登记冻结表", name));
            assert_eq!(off, &want, "字段 {} 偏移 {} != 冻结值 {}：{}", name, off, want, ABILAY_MSG);
        }
        assert_eq!(size_of::<Config>(), EXPECTED_SIZE, "总大小 {} != 冻结值 {}：{}", size_of::<Config>(), EXPECTED_SIZE, ABILAY_MSG);
    }
}
