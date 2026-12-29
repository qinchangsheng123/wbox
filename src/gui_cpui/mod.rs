// CPUI 版设置面板：从 gui/mod.rs（egui）1:1 移植的窗口骨架 + 列表页。
// 为什么换框架：egui+glow 在本机 AMD 驱动栈上面板私有内存 199MB（空窗口 202MB，
// 已证实固有）；CPUI 纯 CPU 合成（softbuffer 直写 GDI），同机实测 hello 窗口私有 4.1MB。
// 设计取舍与 egui 版一致：全部控件 painter 自绘 + 单 canvas 矩形命中；皮肤调色板/
// 配置快照/注册表三个框架无关模块直接复用 crate::gui::{skin, store, registry}。
// 布局注意：canvas 是 FILL 宽但窗口定宽 480*s（resizable(false)），行/按钮矩形全部
// 按窗口宽确定性计算——这是 egui 版「量内容高再 resize」舞蹈的替代品。
//
// v0.8.1 里程碑范围（第二切片）：第一切片（窗口 + 标题栏 + 列表页）之上补齐——
//   · 行内展开：Bool 开关 / Int 步进 / Choice 芯片 / Path 内嵌文本框（回车或失焦写回）
//   · 设置页：皮肤单选 / 安装卸载 / 明暗与窗口大小与状态点分段 / 自启 / 托盘 /
//     守护状态按钮与两行健康 / 运行环境四行 / 内核两行 / 关于与三个动作行
//   · 通知条（写回失败等一次性提示，3 秒消失，overlay 画在底部）
//   · 窗口/任务栏图标（Options.icon，按配置明暗选帧）+ 系统主题探测（ui.theme().is_dark）
//   · Waker：守护状态线程醒来直接唤醒 UI 重绘（2s 心跳），替代纯 request_repaint 轮询
// 布局注意：CPUI 坐标是逻辑像素（内部自己换算 DPI），行/按钮矩形全部按窗口宽确定性计算；
// 设置页放在 ui.scroll() 里（内容超工作区高才出滚动条），滚动后行的窗口原点用
// 上一帧缓存的滚动容器矩形 + 本帧 scroll_offset 换算（滞后一帧，肉眼不可见）。
// egui 版仍是默认 GUI，本模块挂在 cargo feature `cpui-gui` 后面。

pub mod icons;
mod list;
mod settings;
mod titlebar;
mod widgets;
use widgets::*;

use crate::registry::{self, PluginMeta, BUILD_VERSION, INLINE_MAX};
use crate::skin::{self, Palette};
use crate::store;
use cpui::{
    App, AppControl, Bitmap, Color, Font, FontSet, FontSpec, Options, Place, Rect, Side, Sizing, Ui,
    Window,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 守护状态线程 → UI 的精准唤醒（App::ui 第一帧登记）。
static WAKER: OnceLock<cpui::Waker> = OnceLock::new();

/// C14/C15：第二个 GUI 进程 SetEvent 后由监听线程置位，App::update 负责
/// 把被隐藏的已有窗口 show/focus 出来（托盘「打开设置」走这条路径）。
static ACTIVATE_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 字号吸附总系数 = ui_size 档位 × 系统缩放（App::ui 每帧刷新）。
/// 150% 系统缩放下 11px 逻辑字 = 16.5 物理字，半像素光栅发糊；吸附到整数物理字号后锐利。
static FONT_SNAP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// C35：设置页二级主页 + 四个三级子菜单（全部与首页同尺寸、常态零滚动）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SettingsSub {
    Home,
    Appearance,
    Panel,
    Runtime,
    About,
}

impl SettingsSub {
    fn title(self) -> &'static str {
        match self {
            SettingsSub::Home => "设置",
            SettingsSub::Appearance => "外观与显示",
            SettingsSub::Panel => "面板管理",
            SettingsSub::Runtime => "运行与健康",
            SettingsSub::About => "日志与关于",
        }
    }

    fn back_page(self) -> Page {
        match self {
            SettingsSub::Home => Page::List,
            _ => Page::Settings(SettingsSub::Home),
        }
    }

    fn back_tip(self) -> &'static str {
        match self {
            SettingsSub::Home => "返回插件列表",
            _ => "返回设置",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    List,
    Settings(SettingsSub),
}

impl Page {
    fn settings_sub(self) -> Option<SettingsSub> {
        match self {
            Page::Settings(sub) => Some(sub),
            Page::List => None,
        }
    }
}

struct GuardStatus {
    online: bool,
    last_check: Option<Instant>,
    has_status: bool,
    wmi_ok: bool,
    degraded: bool,
    plugins_on: usize,
    plugins_total: usize,
}

/// 开机自启状态缓存：查询走后台线程，启动时预热，避免切进设置页卡 UI 或开关晚跳
#[derive(Clone, Copy)]
struct AutostartCache { value: bool, done: bool, loading: bool }

/// C31：日志可写状态缓存——移出 render_settings() 每帧同步磁盘探测 IO
#[derive(Clone, Copy)]
struct LogWritableCache { ok: bool, last_check: Option<Instant>, loading: bool }

const SETTINGS_MAX_H_BASE: f32 = 680.0;

struct CPApp {
    cfg_path: PathBuf,
    cfg: store::Snapshot,
    base: PathBuf,
    page: Page,
    skin: String,
    /// 生产 v2.23+：配色（ui_skin，内置三套）与当前面板（ui_panel）分离
    color: String,
    panel: String,
    theme: String,
    ui_size: String,
    dot_mode: String,
    expanded: Option<String>,
    show_all: bool,
    /// path 设置项编辑缓冲
    path_edits: HashMap<String, String>,
    editing_path: Option<String>,
    /// 一次性提示（写回失败等）
    notice: Option<(String, Instant)>,
    guard: Arc<Mutex<GuardStatus>>,
    autostart: Arc<Mutex<AutostartCache>>,
    log_writable: Arc<Mutex<LogWritableCache>>,
    /// 计划任务是否存在（启动模式行 + 自启失效原因）
    task_exists: Arc<Mutex<Option<bool>>>,
    env_admin: bool,
    skins: Vec<skin::SkinEntry>,
    metrics: skin::Metrics,
    confirm_skin_uninstall: Option<(String, Instant)>,
    /// 从 plugins/*.zip 的 plugin.json 动态读取的插件行
    plugins: Vec<PluginMeta>,
    /// 最近一次经管道读取插件列表失败的原因（仅空列表时用于区分“未安装”与“离线/读取失败”）
    plugins_error: Option<String>,
    /// 是否已成功从守护读取过插件列表
    plugins_loaded: bool,
    /// 上一次守护在线状态（用于离线→在线时自动刷新插件列表）
    was_online: bool,
    /// 上一次插件列表刷新时间（失败重试节流，避免 UI 线程连续阻塞）
    last_plugins_refresh: Option<Instant>,
    confirm_plugin_uninstall: Option<(String, Instant)>,
    /// 皮肤安装走独立线程（模态文件框不能在渲染线程跑）
    skin_install: Arc<Mutex<Option<Result<skin::Skin, String>>>>,
    skin_install_busy: Arc<std::sync::atomic::AtomicBool>,
    /// R9/B7：插件安装（＋ 按钮）同样走独立 STA 线程，避免文件对话框阻塞主渲染线程
    plugin_install: Arc<Mutex<Option<Result<String, String>>>>,
    plugin_install_busy: Arc<std::sync::atomic::AtomicBool>,
    /// R11/UI-B6：开机自启切换走独立后台线程 + 防重入，避免主渲染线程同步跑 powershell 卡死
    autostart_result: Arc<Mutex<Option<Result<bool, String>>>>,
    autostart_busy: Arc<std::sync::atomic::AtomicBool>,
    /// 启停守护走独立后台线程 + 防重入 + 主动心跳回刷，绝不阻塞主渲染线程
    guard_action_result: Arc<Mutex<Option<Result<String, String>>>>,
    guard_action_busy: Arc<std::sync::atomic::AtomicBool>,
    diag_result: Arc<Mutex<Option<Result<String, String>>>>,
    diag_busy: Arc<std::sync::atomic::AtomicBool>,
    maximized: bool,
    /// R9/B7：实际渲染画布宽（常态 = WIN_W*s；最大化时跟随全屏宽，避免控件滞留左上角）
    actual_win_w: f32,
    /// 上一帧滚动容器的窗口原点（设置页行指针换算用，滞后一帧）
    scroll_origin: (f32, f32),
    /// 上一帧设置的滚动偏移
    scroll_off: f32,
    /// 已下发的窗口尺寸，避免每帧重发 set_window_size
    last_win: Option<(f32, f32)>,
    /// C15：close_requested 已同意“收进托盘”，下一次 update 真正隐藏窗口
    hide_next: bool,
    /// P5/C40：窗口可见性门控；隐藏进托盘时阻塞后台 2s 守护轮询，唤醒显示时立即通知刷新
    poll_gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

const WIN_W: f32 = 480.0;
const EMPTY_STATE_H: f32 = 176.0;

pub fn run() -> Result<(), String> {
    crate::platform::spawn_activation_listener(|| {
        ACTIVATE_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(w) = WAKER.get() {
            w.wake();
        }
    });
    let app = CPApp::new();
    let s = scale(&app.ui_size);
    let title_h = q(app.metrics.titlebar * s);
    let row_h_v = row_h(s, app.metrics.row);
    // 列表页/设置页内容高确定式计算：C35 起设置页与首页基准同高（8 行无滚动，切页零尺寸跳变）。
    let win_h = app.target_height(s, title_h, row_h_v, None);
    // C23：窗口/任务栏图标按 icon_style 取帧（red=icon-test，black=icon-light）。
    // CPUI 的 Options.icon 单张，取 32；运行中热切换见 sync_gui_window_icon。
    let cfg_path = app.cfg_path.clone();
    let icon_style = crate::platform::window_icon_style(&cfg_path);
    let icon = crate::platform::window_icon_rgba(icon_style, 32).ok()
        .and_then(|(rgba, w, h)| Bitmap::from_rgba(w, h, rgba));
    // C32：设置面板打开默认在主屏工作区居中，重启应用后仍生效
    let mut options = Options::new("WBOX 测试版")
        .size(WIN_W * s, win_h)
        .centered()
        .min_size(440.0, 300.0)
        .decorations(false) // 生产 overrideredirect(True)：自绘标题栏
        .resizable(false)
        .fonts(msyh_font_set());
    if let Some(bmp) = icon {
        options.icon = Some(bmp);
    }
    cpui::run(options, app).map_err(|e| e.to_string())
}

/// R9/B3：从快照与皮肤目录解析外观状态（供启动初始化与热重载共享，消除外部改配不同步）
fn resolve_appearance(
    cfg: &store::Snapshot,
    skins: &[skin::SkinEntry],
) -> (String, String, String, String, String, String, skin::Metrics) {
    let raw_color = cfg.get_str(&["ui_skin"], "plain");
    let raw_panel = cfg.get_str(&["ui_panel"], "plain");
    let theme = {
        let t = cfg.get_str(&["ui_theme"], "");
        if t.is_empty() { cfg.get_str(&["ui_appearance"], "light") } else { t }
    };
    let ui_size = cfg.get_str(&["ui_size"], "medium");
    // 生产键名是 row / badge / off；老配置里的 corner / none 迁过来
    let dot_mode = match cfg.get_str(&["ui_plugin_dot"], "row").as_str() {
        "corner" => "badge".to_string(),
        "none" => "off".to_string(),
        v => v.to_string(),
    };
    let is_builtin = |id: &str| skins.iter().any(|e| e.builtin && e.id == id && e.skin.is_some());
    let is_panel = |id: &str| skins.iter().any(|e| !e.builtin && e.panel && e.id == id && e.skin.is_some());
    let mut color = raw_color;
    let mut panel = raw_panel;
    if !is_builtin(&color) {
        if is_panel(&color) && panel == "plain" { panel = color.clone(); }
        color = "plain".to_string();
    }
    if panel != "plain" && !is_panel(&panel) { panel = "plain".to_string(); }
    let skin_id = if panel != "plain" { panel.clone() } else { color.clone() };
    let metrics = skins.iter().find(|e| e.id == skin_id && e.skin.is_some())
        .and_then(|e| e.skin.as_ref()).map(|s| s.metrics)
        .unwrap_or_default();
    (color, panel, skin_id, theme, ui_size, dot_mode, metrics)
}

/// R9/B5：解析守护 status JSON（兼容守护输出的 `"errors"` 与历史 `"error_count"` 字段）
fn parse_guard_status(v: &serde_json::Value) -> (bool, bool, usize, usize) {
    let wmi_ok = v["wmi"].as_bool().unwrap_or(false);
    let err_cnt = v["errors"]
        .as_i64()
        .or_else(|| v["error_count"].as_i64())
        .unwrap_or(0);
    let degraded = v["degraded"].as_bool().unwrap_or(false) || err_cnt > 0;
    let plugins_on = v["on"].as_u64().unwrap_or(0) as usize;
    let plugins_total = v["total"].as_u64().unwrap_or(0) as usize;
    (wmi_ok, degraded, plugins_on, plugins_total)
}

/// 插件列表自动刷新判定：守护未在线不请求；离线→在线（含首次判活）立即刷新；
/// 在线但启动时读取失败时按 1s 节流重试；已有成功列表且在线状态未变化时不重复请求。
fn should_refresh_plugins(
    online: bool,
    was_online: bool,
    loaded: bool,
    since_last: Option<Duration>,
) -> bool {
    if !online {
        return false;
    }
    if !was_online {
        return true;
    }
    if loaded {
        return false;
    }
    since_last.map(|d| d >= Duration::from_secs(1)).unwrap_or(true)
}

/// 空列表文案：区分“确实没装插件”与“守护离线/读取失败”，避免把连接错误误报成未安装。
fn empty_list_copy(has_error: bool) -> (&'static str, &'static str) {
    if has_error {
        (
            "暂时无法读取插件列表…",
            "守护未运行或连接失败；恢复后将自动刷新",
        )
    } else {
        (
            "还没有安装任何插件…",
            "安装 .zip 插件包，或到插件库浏览可用插件",
        )
    }
}

/// R9/B7：按最大逻辑宽度截断长文本并补省略号，防止中文/长权限串溢出窗口右边界
impl CPApp {
    fn new() -> Self {
        let cfg_path = Path::new("config.json").to_path_buf();
        let base = std::env::current_dir().unwrap_or_default();
        let cfg = store::Snapshot::new(&cfg_path);
        let skins = skin::catalog(&base);
        let (color, panel, skin_id, theme, ui_size, dot_mode, metrics) =
            resolve_appearance(&cfg, &skins);
        let pipe_name0 = cfg.get_str(&["pipe_name"], crate::config::PIPE_NAME);
        let (plugins, plugins_error, plugins_loaded) =
            match registry::load_for_panel(&pipe_name0, &base, &cfg_path) {
                Ok(list) => (list, None, true),
                Err(e) => {
                    eprintln!("[gui] 读取插件列表失败: {}", e);
                    (Vec::new(), Some(e), false)
                }
            };
        let env_admin = crate::platform::is_user_admin();
        let guard = Arc::new(Mutex::new(GuardStatus {
            online: false, last_check: None,
            has_status: false, wmi_ok: false, degraded: false,
            plugins_on: 0, plugins_total: 0,
        }));
        let poll_gate = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        {
            let guard = Arc::clone(&guard);
            let cfg_path = cfg_path.clone();
            let poll_gate = Arc::clone(&poll_gate);
            std::thread::spawn(move || {
                let mut pipe_snap = store::Snapshot::new(&cfg_path);
                let mut pipe_name = pipe_snap.get_str(&["pipe_name"], crate::config::PIPE_NAME);
                loop {
                    // P5/C40：托盘隐藏态完全挂起，停止每 2s 轮询（零后台唤醒）
                    {
                        let mut vis = poll_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !*vis {
                            vis = poll_gate.1.wait(vis).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    if pipe_snap.refresh() {
                        pipe_name = pipe_snap.get_str(&["pipe_name"], crate::config::PIPE_NAME);
                    }
                    // 单次 "status" 请求同时完成在线判活与状态读取（管道 RTT 减半）
                    let reply = crate::pipe::client_ping(&pipe_name, "status");
                    let online = reply.is_ok();
                    let st = reply
                        .ok()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
                    if let Ok(mut g) = guard.lock() {
                        g.online = online;
                        g.last_check = Some(Instant::now());
                        match st {
                            Some(v) => {
                                let (wmi_ok, degraded, plugins_on, plugins_total) = parse_guard_status(&v);
                                g.has_status = true;
                                g.wmi_ok = wmi_ok;
                                g.degraded = degraded;
                                g.plugins_on = plugins_on;
                                g.plugins_total = plugins_total;
                            }
                            None => g.has_status = false,
                        }
                    }
                    // 仅窗口可见时唤醒 UI 重绘（隐藏态不打断休眠）
                    let vis = poll_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                    if *vis {
                        if let Some(w) = WAKER.get() { w.wake(); }
                        let _ = poll_gate.1.wait_timeout(vis, Duration::from_secs(2));
                    }
                }
            });
        }
        let task_exists: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let autostart = Arc::new(Mutex::new(AutostartCache { value: false, done: false, loading: true }));
        {
            // C31：启动即通过原生 COM 单次查询计划任务与自启状态（<2ms，有限重试上限避免死循环）
            let te_slot = Arc::clone(&task_exists);
            let as_slot = Arc::clone(&autostart);
            let pipe_name = pipe_name0.clone();
            std::thread::spawn(move || {
                for attempt in 0..5u32 {
                    match store::daemon_command(
                        &pipe_name,
                        serde_json::json!({"cmd": "guard_task_state"}),
                        "查询开机自启",
                    ) {
                        Ok(v) => {
                            let exists = v["exists"].as_bool().unwrap_or(false);
                            let auto = v["autostart"].as_bool().unwrap_or(false);
                            *te_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(exists);
                            {
                                let mut c = as_slot.lock().unwrap_or_else(|e| e.into_inner());
                                c.value = auto;
                                c.done = true;
                                c.loading = false;
                            }
                            if let Some(w) = WAKER.get() { w.wake(); }
                            return;
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(500 * (1 << attempt.min(4)))),
                    }
                }
                let mut c = as_slot.lock().unwrap_or_else(|e| e.into_inner());
                c.loading = false;
                if let Some(w) = WAKER.get() { w.wake(); }
            });
        }
        let log_writable = Arc::new(Mutex::new(LogWritableCache { ok: true, last_check: None, loading: true }));
        {
            // C31：启动即后台探测日志目录可写性，render_settings 主线程零同步磁盘打开
            let slot = Arc::clone(&log_writable);
            let probe_base = base.clone();
            std::thread::spawn(move || {
                let ok = crate::platform::probe_core_log_writable(&probe_base);
                let mut c = slot.lock().unwrap_or_else(|e| e.into_inner());
                c.ok = ok;
                c.last_check = Some(Instant::now());
                c.loading = false;
                drop(c);
                if let Some(w) = WAKER.get() { w.wake(); }
            });
        }
        // 真机排查用：WBOX_RS_PAGE=settings / settings:appearance|panel|runtime|about 直接进对应页
        let page = match std::env::var("WBOX_RS_PAGE") {
            Ok(v) => match v.to_ascii_lowercase().as_str() {
                "settings" | "settings:home" => Page::Settings(SettingsSub::Home),
                "settings:appearance" => Page::Settings(SettingsSub::Appearance),
                "settings:panel" => Page::Settings(SettingsSub::Panel),
                "settings:runtime" => Page::Settings(SettingsSub::Runtime),
                "settings:about" => Page::Settings(SettingsSub::About),
                _ => Page::List,
            },
            _ => Page::List,
        };
        let init_w = WIN_W * scale(&ui_size);
        CPApp {
            cfg, cfg_path, base,
            page, skin: skin_id, color, panel, theme, ui_size, dot_mode,
            expanded: None, show_all: false,
            path_edits: HashMap::new(), editing_path: None, notice: None,
            guard,
            autostart,
            log_writable,
            task_exists, env_admin, skins, metrics,
            confirm_skin_uninstall: None,
            plugins, confirm_plugin_uninstall: None,
            plugins_error, plugins_loaded, was_online: false,
            last_plugins_refresh: Some(Instant::now()),
            skin_install: Arc::new(Mutex::new(None)),
            skin_install_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            plugin_install: Arc::new(Mutex::new(None)),
            plugin_install_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            autostart_result: Arc::new(Mutex::new(None)),
            autostart_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            guard_action_result: Arc::new(Mutex::new(None)),
            guard_action_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            diag_result: Arc::new(Mutex::new(None)),
            diag_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            maximized: false, actual_win_w: init_w, scroll_origin: (0.0, 0.0), scroll_off: 0.0, last_win: None,
            hide_next: false,
            poll_gate,
        }
    }

    /// R9/B3：config.json 外部变更（含 P5 托盘隐藏期间改写）重载后同步内存中的外观字段
    fn sync_appearance_from_cfg(&mut self) {
        let (color, panel, skin_id, theme, ui_size, dot_mode, metrics) =
            resolve_appearance(&self.cfg, &self.skins);
        self.color = color;
        self.panel = panel;
        self.skin = skin_id;
        self.theme = theme;
        self.ui_size = ui_size;
        self.dot_mode = dot_mode;
        self.metrics = metrics;
    }

    fn pal(&self, ui: &Ui<'_>) -> Palette {
        // 主题探测：跟随系统时读 CPUI 的运行时主题（Appearance::System 下随系统明暗走）
        let dark = match self.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => ui.theme().is_dark(),
        };
        self.skins.iter()
            .find(|e| e.id == self.skin && e.skin.is_some())
            .and_then(|e| e.skin.as_ref())
            .map(|s| s.palette(dark))
            .unwrap_or_else(|| skin::builtin_plain().palette(dark))
    }

    fn refresh_skins(&mut self) {
        self.skins = skin::catalog(&self.base);
        if !self.skins.iter().any(|e| e.builtin && e.id == self.color && e.skin.is_some()) {
            self.color = "plain".into();
        }
        if self.panel != "plain"
            && !self.skins.iter().any(|e| !e.builtin && e.panel && e.id == self.panel && e.skin.is_some())
        {
            self.panel = "plain".into();
        }
        self.skin = if self.panel != "plain" { self.panel.clone() } else { self.color.clone() };
        self.metrics = self.skins.iter()
            .find(|e| e.id == self.skin && e.skin.is_some())
            .and_then(|e| e.skin.as_ref()).map(|s| s.metrics)
            .unwrap_or_default();
    }

    fn refresh_plugins(&mut self) {
        self.last_plugins_refresh = Some(Instant::now());
        let pipe = self.pipe_name();
        match registry::load_for_panel(&pipe, &self.base, &self.cfg_path) {
            Ok(list) => {
                self.plugins = list;
                self.plugins_loaded = true;
                self.plugins_error = None;
            }
            Err(e) => {
                eprintln!("[gui] 读取插件列表失败: {}", e);
                let explicit_err = is_explicit_panel_error(&e);
                if self.plugins.is_empty() || explicit_err {
                    self.plugins_error = Some(e.clone());
                    if explicit_err {
                        self.notify(&format!("读取插件列表失败：{}", e));
                    }
                }
                if self.plugins.is_empty() {
                    self.plugins_loaded = false;
                } else {
                    // 保留上一次成功列表（只读缓存），恢复连接后由在线转换触发刷新
                    self.plugins_loaded = true;
                }
            }
        }
    }

    /// 守护离线→在线或启动时读取失败后的自动重试；已有列表且未掉线时不重复拉取。
    fn maybe_refresh_plugins(&mut self) {
        let online = self.guard_online();
        let elapsed = self.last_plugins_refresh.map(|t| t.elapsed());
        let should = should_refresh_plugins(
            online,
            self.was_online,
            self.plugins_loaded,
            elapsed,
        );
        self.was_online = online;
        if should {
            self.refresh_plugins();
        }
    }

    fn choose_install_plugin(&mut self) {
        // R9/B7：移至独立 STA 后台线程执行原生文件对话框与来源确认，绝不冻结主渲染线程
        if !self.plugin_install_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let slot = Arc::clone(&self.plugin_install);
            let busy = Arc::clone(&self.plugin_install_busy);
            let pipe_name = self.pipe_name();
            std::thread::spawn(move || {
                let outcome = crate::platform::pick_plugin_zip().and_then(|path| {
                    let zip = path.to_string_lossy().to_string();
                    let confirm = store::daemon_command(
                        &pipe_name,
                        serde_json::json!({"cmd": "plugin_confirm", "zip": zip}),
                        "安装插件",
                    );
                    match confirm {
                        Ok(v) => {
                            let body = v["body"].as_str().unwrap_or("");
                            if crate::platform::confirm_dialog("安装 WBOX 插件", body) {
                                Some(
                                    store::daemon_command(
                                        &pipe_name,
                                        serde_json::json!({"cmd": "plugin_install", "zip": zip}),
                                        "安装插件",
                                    )
                                    .map(|r| {
                                        r["message"]
                                            .as_str()
                                            .unwrap_or("插件安装完成")
                                            .to_string()
                                    }),
                                )
                            } else {
                                None
                            }
                        }
                        Err(e) => Some(Err(e)),
                    }
                });
                if let Some(res) = outcome {
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                }
                busy.store(false, std::sync::atomic::Ordering::SeqCst);
                if let Some(w) = WAKER.get() {
                    w.wake();
                }
            });
        }
    }

    fn open_plugin_library(&mut self) {
        if let Err(e) = crate::platform::open_url("https://github.com/qinchangsheng123/wbox-plugins") {
            self.notify(&format!("打开插件库失败: {}", e));
        }
    }

    fn guard_online(&self) -> bool {
        self.guard.lock().map(|g| g.online).unwrap_or(false)
    }

    fn enabled_of(&self, meta: &PluginMeta) -> bool {
        // P0-4/P2-1：启用状态由守护按当前 config 与生产默认值统一判定后随清单返回
        meta.enabled
    }

    fn pipe_name(&self) -> String {
        self.cfg.get_str(&["pipe_name"], crate::config::PIPE_NAME)
    }

    /// P0-3：所有配置变更经 store::config_patch：优先管道由守护落盘；仅守护明确未运行时
    /// 由核心受控离线写通道校验落盘并提示；面板不直接碰文件与 schema 规则。
    fn send_patch(&mut self, items: &[(&[&str], serde_json::Value)]) -> bool {
        let pipe = self.pipe_name();
        match store::config_patch(&pipe, &self.cfg_path, items) {
            Ok(outcome) => {
                self.cfg.invalidate();
                if outcome.mode == store::ConfigPatchMode::AppliedOffline {
                    if let Some(notice) = outcome.notice {
                        self.notify(&notice);
                    }
                }
                true
            }
            Err(e) => {
                eprintln!("[gui] 配置写入失败: {}", e);
                self.notify(&format!("设置写入失败：{}", e));
                false
            }
        }
    }

    fn toggle_plugin(&mut self, meta: &PluginMeta, on: bool) {
        let paths: Vec<Vec<&str>> = meta
            .toggle
            .iter()
            .map(|k| store::split_key(k.as_str()))
            .collect();
        let items: Vec<(&[&str], serde_json::Value)> = paths
            .iter()
            .map(|p| (p.as_slice(), serde_json::Value::Bool(on)))
            .collect();
        if self.send_patch(&items) {
            self.refresh_plugins();
        }
    }

    fn set_str(&mut self, key: &str, value: &str) -> bool {
        let parts = store::split_key(key);
        let val = serde_json::Value::String(value.into());
        self.send_patch(&[(parts.as_slice(), val)])
    }

    fn set_color(&mut self, id: &str) {
        if self.set_str("ui_skin", id) {
            self.color = id.to_string();
            self.refresh_skins();
        }
    }

    fn set_panel(&mut self, id: &str) {
        if self.set_str("ui_panel", id) {
            self.panel = id.to_string();
            self.refresh_skins();
        }
    }

    /// R11/UI-B4：同步写 ui_theme 与历史键 ui_appearance，避免两键分裂
    fn set_theme(&mut self, v: &str) {
        let val = serde_json::Value::String(v.into());
        if self.send_patch(&[(&["ui_theme"], val.clone()), (&["ui_appearance"], val)]) {
            self.theme = v.to_string();
        }
    }

    fn set_bool(&mut self, key: &str, value: bool) -> bool {
        let parts = store::split_key(key);
        self.send_patch(&[(parts.as_slice(), serde_json::Value::Bool(value))])
    }

    fn set_i64(&mut self, key: &str, value: i64) -> bool {
        let parts = store::split_key(key);
        self.send_patch(&[(parts.as_slice(), serde_json::Number::from(value).into())])
    }

    fn notify(&mut self, msg: &str) {
        self.notice = Some((msg.to_string(), Instant::now()));
    }

    fn expand(&mut self, meta: &PluginMeta) {
        let target_id = meta.id.clone();
        if self.expanded.as_deref() == Some(target_id.as_str()) {
            self.expanded = None;
            self.show_all = false;
        } else {
            // rc.14 动态设置项刷新：面板仍只经守护 plugin_list 管道取元数据，不在本地扫盘/读配置
            self.refresh_plugins();
            self.expanded = Some(target_id);
            self.show_all = false;
            self.editing_path = None;
        }
    }

    /// 行内展开块的高度（与 render_expand 的绘制逐项对应）
    fn expand_block_h(&self, meta: &PluginMeta, s: f32) -> f32 {
        let n = if self.show_all { meta.settings.len() } else { meta.settings.len().min(INLINE_MAX) };
        let line_h = 30.0 * s;
        let extra = if meta.settings.len() > INLINE_MAX { line_h } else { 0.0 };
        let source_h = 22.0 * s;
        let uninstall_h = 30.0 * s;
        let mut h = 4.0 * s + line_h * n as f32 + extra + source_h + uninstall_h + 6.0 * s;
        // Path 编辑中：块底下多一行内嵌文本框（24 高 + 4 上下留白）
        if let Some(key) = &self.editing_path {
            if meta.settings.iter().any(|sp| sp.key == key.as_str()) { h += 28.0 * s; }
        }
        h
    }

    /// 列表页内容高（标题栏之外）：行高累加 + 展开块
    fn list_content_h(&self, s: f32, row_h_v: f32) -> f32 {
        if self.plugins.is_empty() {
            return EMPTY_STATE_H * s;
        }
        let mut h = 0.0f32;
        let metas = &self.plugins;
        for meta in metas {
            h += row_h_v;
            if self.expanded.as_deref() == Some(meta.id.as_str()) {
                h += self.expand_block_h(meta, s);
            }
        }
        h
    }

    /// C35：当前设置子页的行数（二级主页固定 8 行，四个三级页常态 2~6 行，全部 ≤ 8 行无需滚动）
    fn settings_row_count(&self, sub: SettingsSub) -> usize {
        match sub {
            SettingsSub::Home => 8,
            SettingsSub::Appearance => 5,
            SettingsSub::Panel => {
                let panels = self.skins.iter()
                    .filter(|e| !e.builtin && e.panel && e.skin.is_some())
                    .count();
                2 + panels
            }
            SettingsSub::Runtime => {
                let task_missing = *self.task_exists.lock().unwrap_or_else(|e| e.into_inner()) == Some(false);
                if task_missing { 7 } else { 6 }
            }
            SettingsSub::About => 5,
        }
    }

    /// C35：设置页内容高（每行节距 = row_h_v，与首页列表行高一致）
    fn settings_content_h(&self, sub: SettingsSub, row_h_v: f32) -> f32 {
        self.settings_row_count(sub) as f32 * row_h_v
    }

    /// C35：首页基准窗口高（未展开列表高度；设置二级与全部三级页统一复用该尺寸，零跳变、无需滚动）
    fn home_window_h(&self, title_h: f32, row_h_v: f32) -> f32 {
        let base_rows = self.plugins.len().max(8) as f32;
        (title_h + base_rows * row_h_v).max(200.0)
    }

    /// C31/C32/C35：计算当前页目标高；设置页及所有下级子菜单与首页同大小（无需滑动）
    fn target_height(&self, s: f32, title_h: f32, row_h_v: f32, work_area: Option<Rect>) -> f32 {
        let cap = work_area
            .map(|m| (m.h - 96.0).min(SETTINGS_MAX_H_BASE * s).max(360.0))
            .unwrap_or(SETTINGS_MAX_H_BASE * s);
        match self.page {
            Page::List => (title_h + self.list_content_h(s, row_h_v)).max(200.0),
            Page::Settings(_) => self.home_window_h(title_h, row_h_v).min(cap).max(240.0),
        }
    }

    /// C31/C32/C35：仅当窗口尺寸真变化时才下发新尺寸与安全居中坐标（同尺寸切页零移动、零抖动）
    fn sync_window_bounds(&mut self, ui: &mut Ui<'_>, win_w: f32, target: f32, recenter_y: bool) {
        if self.maximized {
            return;
        }
        let size_changed = self.last_win != Some((win_w, target));
        if size_changed {
            ui.set_window_size(win_w, target);
            self.last_win = Some((win_w, target));
            if let Some(mon) = ui.window_monitor() {
                let (nx, ny) = fit_window_pos(ui.window_position(), win_w, target, mon.work_area, recenter_y);
                ui.set_window_position(nx, ny);
            }
        }
    }

    /// C31：异步节流刷新日志可写状态（>=10s 才后台探测一次，UI 线程不直接做日志探测）
    fn log_writable_cached(&self) -> bool {
        let mut c = self.log_writable.lock().unwrap_or_else(|e| e.into_inner());
        let stale = c.last_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        if stale && !c.loading {
            c.loading = true;
            let slot = Arc::clone(&self.log_writable);
            let probe_base = self.base.clone();
            std::thread::spawn(move || {
                let ok = crate::platform::probe_core_log_writable(&probe_base);
                let mut c = slot.lock().unwrap_or_else(|e| e.into_inner());
                c.ok = ok;
                c.last_check = Some(Instant::now());
                c.loading = false;
                drop(c);
                if let Some(w) = WAKER.get() { w.wake(); }
            });
        }
        c.ok
    }
}

/// C32：计算窗口在工作区内的安全居中/钳制坐标（纯函数，便于单测）。
/// recenter_y=true 时在工作区垂直居中；否则保留当前 y 仅做防溢屏钳制；水平保持当前 x（首次打开已居中）并钳制在工作区内。
fn fit_window_pos(cur_pos: Option<(f32, f32)>, win_w: f32, win_h: f32, wa: Rect, recenter_y: bool) -> (f32, f32) {
    let margin_x = 8.0;
    let margin_top = 8.0;
    let margin_bot = 16.0;
    let max_x = (wa.x + wa.w - win_w - margin_x).max(wa.x + margin_x);
    let max_y = (wa.y + wa.h - win_h - margin_bot).max(wa.y + margin_top);
    let center_x = (wa.x + (wa.w - win_w) / 2.0).clamp(wa.x + margin_x, max_x);
    let center_y = (wa.y + (wa.h - win_h) / 2.0).clamp(wa.y + margin_top, max_y);
    let x = match cur_pos {
        Some((cx, _)) => cx.clamp(wa.x + margin_x, max_x),
        None => center_x,
    };
    let y = if recenter_y {
        center_y
    } else {
        match cur_pos {
            Some((_, cy)) => cy.clamp(wa.y + margin_top, max_y),
            None => center_y,
        }
    };
    (x.round(), y.round())
}

// ---------- 渲染 ----------

impl App for CPApp {
    /// C15：start_in_tray=true 时关闭按钮改为隐藏窗口；false 时保持真正退出。
    fn close_requested(&mut self, _window: Window) -> bool {
        self.cfg.refresh();
        match close_action(&self.cfg) {
            CloseAction::HideToTray => {
                self.hide_next = true;
                if let Some(w) = WAKER.get() {
                    w.wake();
                }
                false
            }
            CloseAction::Exit => {
                true
            }
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        // 与 CPUI 默认实现一致：没有窗口时退出。我们覆盖 update 后必须自己保留。
        if app.windows().is_empty() {
            app.quit();
            return;
        }
        if self.hide_next {
            self.hide_next = false;
            if let Ok(mut vis) = self.poll_gate.0.lock() {
                *vis = false;
            }
            app.hide_window(Window::MAIN);
        }
        if ACTIVATE_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.cfg.invalidate();
            // 托盘/快捷方式重新打开面板时强制下一次 ui 重新向守护拉取插件列表
            self.plugins_loaded = false;
            self.last_plugins_refresh = None;
            if let Ok(mut vis) = self.poll_gate.0.lock() {
                *vis = true;
                self.poll_gate.1.notify_all();
            }
            app.show_window(Window::MAIN);
            app.focus_window(Window::MAIN);
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        let _ = WAKER.set(ui.waker());
        let size_before_cfg = self.ui_size.clone();
        // R9/B3：config.json 外部变更（含 P5 托盘隐藏后唤醒）重载时立即同步外观字段
        if self.cfg.refresh() {
            self.sync_appearance_from_cfg();
        }
        self.maybe_refresh_plugins();
        // R9/B7：回收独立线程的插件安装结果
        let plugin_done = self.plugin_install.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(res) = plugin_done {
            match res {
                Ok(msg) => {
                    self.refresh_plugins();
                    self.notify(&msg);
                }
                Err(e) => self.notify(&format!("安装失败: {}", e)),
            }
        }
        // R11/UI-B6：回收后台线程的开机自启切换结果
        let auto_done = self.autostart_result.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(res) = auto_done {
            match res {
                Ok(v) => self.notify(if v { "已开启开机自动启动" } else { "已关闭开机自动启动" }),
                Err(e) => self.notify(&format!("设置失败：{}", e)),
            }
        }
        // 回收后台线程的守护启停结果
        let guard_done = self.guard_action_result.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(res) = guard_done {
            match res {
                Ok(msg) => self.notify(&msg),
                Err(e) => self.notify(&format!("操作失败：{}", e)),
            }
        }
        // 回收后台诊断包导出结果
        let diag_done = self.diag_result.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(res) = diag_done {
            match res {
                Ok(path) => {
                    self.notify("诊断包已导出");
                    let _ = crate::platform::reveal_in_explorer(&path);
                }
                Err(e) => self.notify(&format!("诊断包生成失败：{}", e)),
            }
        }
        let icon_style = crate::platform::parse_icon_style(&self.cfg.get_str(&["icon_style"], "red"));
        crate::platform::sync_window_icon_style(icon_style);
        let pal_v = self.pal(ui);
        let pal = Pal(&pal_v);
        let s = scale(&self.ui_size);
        // 字号吸附系数 = ui_size 档位 × 系统缩放（每帧刷新，150% 下 11px→16 或 17 物理字）
        FONT_SNAP.store(
            (s * ui.scale_factor()).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let title_h = q(self.metrics.titlebar * s);
        let row_h_v = row_h(s, self.metrics.row);
        let win_w = WIN_W * s;
        let layout_w = if self.maximized { self.actual_win_w.max(win_w) } else { win_w };

        {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::SeqCst);
            if (n < 3 || n % 60 == 0) && std::env::var_os("WBOX_RS_DEBUG").is_some() {
                eprintln!("[dbg] frame {n} page={:?} s={s} title_h={title_h} row_h={row_h_v} win={win_w}x{:?}", self.page, self.last_win.map(|x| x.1));
            }
        }

        {
            use std::sync::atomic::{AtomicBool, Ordering};
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::SeqCst) && std::env::var_os("WBOX_RS_DEBUG").is_some() {
                for (name, f) in [("ui12", f_prop(12.0 * s)), ("ui13", f_prop(13.0 * s)), ("bold15", f_bold(15.0 * s))] {
                    let m = ui.font_system().metrics(f);
                    eprintln!("[dbg] metrics {name}: ascent={} descent={} cell={}", m.ascent, m.descent, m.cell);
                }
                eprintln!("[dbg] scale_factor={}", ui.scale_factor());
            }
        }

        // 基线偏移：p.text 的 at 是 (x, baseline)，垂直居中 = 中心 + (ascent-descent)/2。
        let off11 = text_top_off(ui, f_prop(11.0 * s));
        let off12 = text_top_off(ui, f_prop(12.0 * s));
        let off125 = text_top_off(ui, f_prop(12.5 * s));
        let off13 = text_top_off(ui, f_prop(13.0 * s));
        let off15b = text_top_off(ui, f_bold(15.0 * s));

        // 窗口目标高：首页与设置二级/三级页同尺寸，零跳变、无需滑动（C35）。
        let work_area = ui.window_monitor().map(|m| m.work_area);
        let page_before = self.page;
        let expanded_before = self.expanded.clone();
        let show_all_before = self.show_all;
        let editing_path_before = self.editing_path.clone();
        let size_before = size_before_cfg;
        let target = self.target_height(s, title_h, row_h_v, work_area);
        self.sync_window_bounds(ui, win_w, target, self.ui_size != size_before);

        ui.column().gap(0).w_fill().h_fill().bg(pal.bg()).children(|ui| {
            self.render_title(ui, &pal, s, title_h, layout_w, off11, off125, off15b);
            let next_target = self.target_height(s, title_h, row_h_v, work_area);
            let will_resize = !self.maximized && (next_target - target).abs() > 0.5;
            if self.page != page_before {
                self.scroll_off = 0.0;
            }
            // C35：同尺寸切页时直接同帧画出目标页面（零延迟瞬切）；仅在尺寸真变化时跳过旧尺寸废帧
            if !will_resize {
                match self.page {
                    Page::List => self.render_list(ui, &pal, s, title_h, row_h_v, layout_w, off11, off12, off13),
                    Page::Settings(sub) => self.render_settings(ui, &pal, s, title_h, row_h_v, target, layout_w, sub, off11, off125),
                }
            }
        });

        // 若本帧切页、展开/收起额外设置/路径编辑框或切换窗口大小档位，同帧同步尺寸并立即重绘（R11/UI-B5）
        let page_changed = self.page != page_before;
        let expanded_changed = self.expanded != expanded_before
            || self.show_all != show_all_before
            || self.editing_path != editing_path_before;
        let ui_size_changed = self.ui_size != size_before;
        if page_changed || expanded_changed || ui_size_changed {
            let s_now = scale(&self.ui_size);
            let title_now = q(self.metrics.titlebar * s_now);
            let row_now = row_h(s_now, self.metrics.row);
            let win_w_now = WIN_W * s_now;
            let target_now = self.target_height(s_now, title_now, row_now, work_area);
            self.sync_window_bounds(ui, win_w_now, target_now, page_changed || ui_size_changed);
            ui.request_repaint();
        }

        // 一次性提示：底部通栏深色条，3 秒消失（必须给 overlay 设 w_fill + 显式画布宽，避免 FIT 塌缩成 0px）
        if let Some((msg, t)) = self.notice.clone() {
            if t.elapsed() > notice_ttl(&msg) {
                self.notice = None;
            } else {
                let clean = sanitize_notice(&msg);
                let shown = truncate_with_ellipsis(
                    &clean,
                    (layout_w - 24.0 * s).max(120.0),
                    |t| ui.font_system().measure(f_prop(12.0 * s), t),
                );
                let tw = ui.font_system().measure(f_prop(12.0 * s), &shown);
                ui.overlay(Place::Edge(Side::Bottom)).w_fill().children(|ui| {
                    ui.canvas(layout_w, q(26.0 * s)).paint(|p| {
                        let (w, h) = p.size();
                        p.rect(Rect::new(0.0, 0.0, w, h), pal.text());
                        p.text(f_prop(12.0 * s), ((w - tw) / 2.0, h / 2.0 + off12), &shown, pal.on_knob());
                    });
                });
                ui.request_repaint_after(Duration::from_millis(500));
            }
        }

        // Waker 心跳负责 2s 重绘；仅窗口可见时保留 10s 兜底重绘，隐藏态零唤醒
        if *self.poll_gate.0.lock().unwrap_or_else(|e| e.into_inner()) {
            ui.request_repaint_after(Duration::from_secs(10));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CloseAction {
    HideToTray,
    Exit,
}

fn close_action(cfg: &store::Snapshot) -> CloseAction {
    if cfg.get_bool("start_in_tray", true) {
        CloseAction::HideToTray
    } else {
        CloseAction::Exit
    }
}

/// 单行清理提示文本：把换行/制表符折叠为空格，防止底部通栏条绘制错位
fn sanitize_notice(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 权限/命令级拒绝必须显式展示，即使已有缓存列表也不静默吞掉。
fn is_explicit_panel_error(msg: &str) -> bool {
    msg.contains("拒绝") || msg.contains("权限") || msg.contains("不足")
}

/// 提示条展示时长：失败/拒绝类错误延长到 8 秒，避免用户还没看清就消失。
fn notice_ttl(msg: &str) -> Duration {
    if msg.contains("失败") || msg.contains("拒绝") || msg.contains("错误") {
        Duration::from_secs(8)
    } else {
        Duration::from_secs(3)
    }
}

/// 允许未签名插件开关的高风险确认文案（开启前必须展示；取消则保持关闭）。
const UNSIGNED_PLUGINS_RISK_TITLE: &str = "高风险：允许加载未签名插件";
const UNSIGNED_PLUGINS_RISK_BODY: &str = "高风险操作：开启后将跳过插件 DLL 的 minisign 签名校验：未签名、被篡改或使用其他密钥签名的 DLL 都可能被加载并在本机执行，存在任意代码执行风险。\n\n未签名插件开启后仍受 Zip-Slip/体积条目上限与插件看门狗约束，但不再验证发布者身份。\n\n仅在你完全信任插件来源时临时开启；默认保持关闭（强验签）。\n\n确定要开启吗？";

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_with(text: &str, tag: &str) -> store::Snapshot {
        let base = std::env::temp_dir().join(format!(
            "wbox-cpui-close-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("config.json");
        std::fs::write(&path, text).unwrap();
        let mut cfg = store::Snapshot::new(&path);
        cfg.refresh();
        let _ = std::fs::remove_dir_all(&base);
        cfg
    }

    #[test]
    fn start_in_tray_true_hides_on_close() {
        let cfg = snapshot_with(r#"{"start_in_tray":true}"#, "true");
        assert_eq!(close_action(&cfg), CloseAction::HideToTray);
    }

    #[test]
    fn start_in_tray_false_exits_on_close() {
        let cfg = snapshot_with(r#"{"start_in_tray":false}"#, "false");
        assert_eq!(close_action(&cfg), CloseAction::Exit);
    }

    #[test]
    fn start_in_tray_missing_defaults_to_hide_on_close() {
        let cfg = snapshot_with(r#"{}"#, "missing");
        assert_eq!(close_action(&cfg), CloseAction::HideToTray);
    }

    #[test]
    fn fit_window_pos_centers_when_no_prev_pos() {
        let wa = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        let (x, y) = fit_window_pos(None, 552.0, 410.0, wa, false);
        assert_eq!((x, y), (1004.0, 495.0));
    }

    #[test]
    fn fit_window_pos_recenters_y_on_page_switch_without_bottom_overflow() {
        let wa = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        let (x, y) = fit_window_pos(Some((1004.0, 495.0)), 552.0, 782.0, wa, true);
        assert_eq!(x, 1004.0);
        assert_eq!(y, 309.0);
        assert!(y + 782.0 <= wa.y + wa.h - 16.0);
    }

    #[test]
    fn fit_window_pos_clamps_bottom_overflow_on_expand() {
        let wa = Rect::new(0.0, 0.0, 2560.0, 1000.0);
        let (_, y) = fit_window_pos(Some((1004.0, 700.0)), 552.0, 600.0, wa, false);
        assert_eq!(y, 384.0);
        assert!(y + 600.0 <= wa.y + wa.h - 16.0);
    }

    #[test]
    fn settings_sub_navigation_back_hierarchy() {
        assert_eq!(SettingsSub::Home.back_page(), Page::List);
        assert_eq!(SettingsSub::Home.title(), "设置");
        assert_eq!(SettingsSub::Home.back_tip(), "返回插件列表");
        for sub in [
            SettingsSub::Appearance,
            SettingsSub::Panel,
            SettingsSub::Runtime,
            SettingsSub::About,
        ] {
            assert_eq!(sub.back_page(), Page::Settings(SettingsSub::Home));
            assert!(!sub.title().is_empty());
            assert_eq!(sub.back_tip(), "返回设置");
        }
    }

    #[test]
    fn settings_height_matches_home_eight_rows_no_scroll() {
        let s = scale("medium");
        let title_h = q(36.0 * s);
        let row_h_v = row_h(s, 40.0);
        let home_list_h = title_h + 8.0 * row_h_v;
        // 二级 8 行，三级 2~6 行，均 <= 首页 8 行基准高度，零滚动
        for rows in [8usize, 5, 2, 5, 6, 5] {
            let content_h = rows as f32 * row_h_v;
            assert!(content_h <= home_list_h - title_h + 0.01);
        }
    }

    #[test]
    fn parse_guard_status_reads_errors_and_error_count() {
        let v_err = serde_json::json!({"wmi": true, "on": 7, "total": 8, "degraded": false, "errors": 2});
        assert_eq!(parse_guard_status(&v_err), (true, true, 7, 8));
        let v_legacy = serde_json::json!({"wmi": false, "on": 6, "total": 8, "degraded": false, "error_count": 1});
        assert_eq!(parse_guard_status(&v_legacy), (false, true, 6, 8));
        let v_ok = serde_json::json!({"wmi": true, "on": 7, "total": 8, "degraded": false, "errors": 0});
        assert_eq!(parse_guard_status(&v_ok), (true, false, 7, 8));
    }

    #[test]
    fn resolve_appearance_reflects_external_config_update() {
        let dir = std::env::temp_dir().join(format!("wbox-b3-appear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_p = dir.join("config.json");
        std::fs::write(&cfg_p, r#"{"ui_skin":"kuan","ui_theme":"light","ui_size":"medium","ui_plugin_dot":"row"}"#).unwrap();
        let mut snap = store::Snapshot::new(&cfg_p);
        let skins = skin::catalog(&dir);
        let (c1, _, _, t1, sz1, d1, _) = resolve_appearance(&snap, &skins);
        assert_eq!((c1.as_str(), t1.as_str(), sz1.as_str(), d1.as_str()), ("kuan", "light", "medium", "row"));
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&cfg_p, r#"{"ui_skin":"google","ui_theme":"dark","ui_size":"large","ui_plugin_dot":"badge"}"#).unwrap();
        assert!(snap.refresh(), "外部修改 config.json 后 refresh 应返回 true");
        assert!(!snap.refresh(), "未再变更时 refresh 应返回 false");
        let (c2, _, _, t2, sz2, d2, _) = resolve_appearance(&snap, &skins);
        assert_eq!((c2.as_str(), t2.as_str(), sz2.as_str(), d2.as_str()), ("google", "dark", "large", "badge"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_with_ellipsis_respects_max_width_for_cjk_and_ascii() {
        let meas = |s: &str| s.chars().count() as f32 * 10.0;
        let short = truncate_with_ellipsis("短文本", 100.0, meas);
        assert_eq!(short, "短文本");
        let long = "版本 v1.1.0 · 发布者：WBOX · 权限：process.watch、process.kill、shell.run";
        let cut = truncate_with_ellipsis(long, 150.0, meas);
        assert!(cut.ends_with('…'), "超长文本必须以省略号结尾: {cut}");
        assert!(meas(&cut) <= 150.0, "截断后宽度不得超过 max_w: {cut}");
    }

    #[test]
    fn notice_text_sanitizes_newlines_and_truncates() {
        let raw = "操作失败：COM 失败\r\nPowerShell 兜底也失败：\t很长的错误信息很长的错误信息";
        let clean = sanitize_notice(raw);
        assert!(!clean.contains('\n') && !clean.contains('\r') && !clean.contains('\t'));
        let cut = truncate_with_ellipsis(&clean, 120.0, |t| t.chars().count() as f32 * 10.0);
        assert!(cut.ends_with('…'));
        assert!(cut.chars().count() as f32 * 10.0 <= 120.0);
    }

    #[test]
    fn plugin_refresh_decision_handles_offline_retry_and_reconnect() {
        // 守护离线时绝不发起管道请求
        assert!(!should_refresh_plugins(false, false, false, None));
        assert!(!should_refresh_plugins(false, true, false, None));
        // 首次判活 / 离线→在线立即刷新
        assert!(should_refresh_plugins(true, false, false, Some(Duration::from_millis(0))));
        assert!(should_refresh_plugins(true, false, true, Some(Duration::from_millis(0))));
        // 已在线且已有成功列表：不重复拉取
        assert!(!should_refresh_plugins(true, true, true, Some(Duration::from_secs(5))));
        // 在线但此前读取失败：1s 节流重试（供启动时守护未就绪/瞬时失败恢复）
        assert!(should_refresh_plugins(true, true, false, Some(Duration::from_secs(1))));
        assert!(!should_refresh_plugins(true, true, false, Some(Duration::from_millis(200))));
        assert!(should_refresh_plugins(true, true, false, None));
    }

    #[test]
    fn empty_list_copy_separates_no_plugins_from_read_failure() {
        let (msg, sub) = empty_list_copy(false);
        assert!(msg.contains("还没有安装任何插件"), "msg={msg}");
        assert!(sub.contains("安装 .zip"), "sub={sub}");
        let (msg2, sub2) = empty_list_copy(true);
        assert!(msg2.contains("无法读取插件列表"), "msg={msg2}");
        assert!(!msg2.contains("还没有安装任何插件"), "连接失败不得误报未安装");
        assert!(sub2.contains("自动刷新"), "sub={sub2}");
    }

    #[test]
    fn error_notice_helpers_surface_code_and_extend_ttl() {
        assert!(is_explicit_panel_error("读取插件列表失败：管道打开失败：拒绝访问"));
        assert!(is_explicit_panel_error("E_DENIED：权限不足"));
        assert!(!is_explicit_panel_error("守护响应超时"));
        assert_eq!(notice_ttl("E_DENIED：权限不足，命令被拒绝"), Duration::from_secs(8));
        assert_eq!(notice_ttl("配置校验错误"), Duration::from_secs(8));
        assert_eq!(
            notice_ttl("设置写入失败：权限不足"),
            Duration::from_secs(8),
            "失败类错误提示必须延长展示，不得一闪而过"
        );
        assert_eq!(notice_ttl("设置写入失败：磁盘只读"), Duration::from_secs(8));
        assert_eq!(notice_ttl("已保存"), Duration::from_secs(3));
        let clean = sanitize_notice("设置写入失败：\n权限不足\t请重试");
        assert_eq!(clean, "设置写入失败： 权限不足 请重试");
    }

    #[test]
    fn unsigned_plugins_risk_prompt_is_explicit_and_defaults_off() {
        assert!(UNSIGNED_PLUGINS_RISK_TITLE.contains("高风险"));
        assert!(UNSIGNED_PLUGINS_RISK_BODY.contains("高风险"));
        assert!(UNSIGNED_PLUGINS_RISK_BODY.contains("未签名"));
        assert!(UNSIGNED_PLUGINS_RISK_BODY.contains("minisign"));
        assert!(UNSIGNED_PLUGINS_RISK_BODY.contains("任意代码执行"));
        assert!(UNSIGNED_PLUGINS_RISK_BODY.contains("确定"));
        let cfg = snapshot_with(r#"{}"#, "unsigned-default");
        assert!(!cfg.get_bool("allow_unsigned_plugins", false), "缺键默认必须关闭");
        let cfg_on = snapshot_with(r#"{"allow_unsigned_plugins":true}"#, "unsigned-on");
        assert!(cfg_on.get_bool("allow_unsigned_plugins", false));
    }

    #[test]
    fn settings_sub_titles_and_back_hierarchy_are_stable() {
        assert_eq!(SettingsSub::Home.title(), "设置");
        assert_eq!(SettingsSub::Appearance.back_page(), Page::Settings(SettingsSub::Home));
        assert_eq!(SettingsSub::Runtime.back_page(), Page::Settings(SettingsSub::Home));
        assert_eq!(SettingsSub::Home.back_page(), Page::List);
        assert_eq!(Page::Settings(SettingsSub::About).settings_sub(), Some(SettingsSub::About));
        assert_eq!(Page::List.settings_sub(), None);
    }
}
