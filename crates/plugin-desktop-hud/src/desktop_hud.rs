// 桌面监控 HUD：移植生产 desktop_hud v1.7.0
//
// 完整对齐项：
//   - 半透明置顶悬浮窗、进游戏自动隐藏/停止采样、退出恢复
//   - 鼠标穿透（WS_EX_TRANSPARENT）、四角/四边居中八位置 + 拖拽 custom
//   - 右键菜单：显示勾选/行为开关/目标显卡（auto/load/LUID 精确）/位置/诊断/恢复/关闭
//   - data/hud.json 运行期覆盖（prefs 键级覆盖 config 基础值 + hidden 持久化）
//   - CPU/内存：GetSystemTimes / GlobalMemoryStatusEx（与生产 hud_metrics 同源）
//   - GPU/显存：PDH 英文计数器按 LUID 选卡 + DXGI 总量；CPU/GPU 频率行
//   - 琥珀/红色阈值变色
// v1.8.1/1.8.2 副列右对齐已对齐；desktop_only 优先 WorkerW 子窗，
// 子窗建窗失败时回退顶层 + HWND_BOTTOM（顶层分层保留半透明）。

use wbox_core::config::{Config, DesktopHudConf};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::os::windows::process::CommandExt;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect,
    SelectObject, SetBkMode, SetTextColor, TextOutW, HDC, PAINTSTRUCT, TRANSPARENT, DEFAULT_CHARSET,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, OUT_DEFAULT_PRECIS, FIXED_PITCH, FF_MODERN, FW_NORMAL,
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    GetDC, ReleaseDC, GetTextExtentPoint32W, HGDIOBJ,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetSystemTimes, SetProcessShutdownParameters};
use windows::Win32::UI::WindowsAndMessaging as uwm;
use windows::Win32::UI::WindowsAndMessaging::SetLayeredWindowAttributes;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

const SHUTDOWN_LEVEL: u32 = 0x100;
/// 采样线程 → 窗口线程的自定义消息（对齐生产 WM_APP_SAMPLE）：
/// 采样在线程里做，窗口线程只读快照重绘，驱动查询偶发变慢不再卡拖拽/菜单。
const WM_APP_SAMPLE: u32 = 0x8000 + 1;
const WM_APP_REFRESH: u32 = 0x8000 + 2;

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// 对齐生产 hud_overlay.py 的颜色常量（COLORREF = 0x00BBGGRR）
const BG: COLORREF = COLORREF(0x0014_1418);  // RGB(24,20,20)
const FG: COLORREF = COLORREF(0x00E6_E6EB);  // RGB(235,230,230)
const DIM: COLORREF = COLORREF(0x009A_9AA0); // RGB(160,154,154)
const WARN: COLORREF = COLORREF(0x0050_A0F0); // 琥珀 RGB(240,160,80)
const HIGH: COLORREF = COLORREF(0x0050_50E6); // 红 RGB(230,80,80)

/// HUD 面板几何（对齐生产 hud_overlay._relayout）：
/// 内边距 = 8*scale、行高 = 字号*1.45、字号 = config.font_size*scale，
/// 宽度按实际文本量出来，不再是固定 240。
fn hud_dpi(hwnd: HWND) -> u32 {
    unsafe {
        let d = GetDpiForWindow(hwnd);
        if d >= 96 { d } else { applied_dpi() }
    }
}

unsafe extern "system" fn find_worker_w(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let def_view = uwm::FindWindowExW(
        Some(hwnd),
        None,
        windows::core::w!("SHELLDLL_DefView"),
        windows::core::PCWSTR::null(),
    );
    if def_view.is_ok() {
        if let Ok(w) = uwm::FindWindowExW(
            None,
            Some(hwnd),
            windows::core::w!("WorkerW"),
            windows::core::PCWSTR::null(),
        ) {
            if !w.0.is_null() {
                *(lparam.0 as *mut HWND) = w;
                return windows::core::BOOL(0);
            }
        }
    }
    windows::core::BOOL(1)
}

/// 找壁纸层 WorkerW（生产 hud_overlay._find_desktop_workerw 同法）：
/// Progman 收到 0x052C 后会在图标层后生成空 WorkerW；找不到回退 Progman。
fn find_desktop_workerw() -> Option<HWND> {
    unsafe {
        let progman = uwm::FindWindowW(
            windows::core::w!("Progman"),
            windows::core::PCWSTR::null(),
        )
        .ok()?;
        if progman.0.is_null() {
            return None;
        }
        let mut done: usize = 0;
        let _ = uwm::SendMessageTimeoutW(
            progman,
            0x052C,
            WPARAM(0),
            LPARAM(0),
            uwm::SEND_MESSAGE_TIMEOUT_FLAGS(0),
            1000,
            Some(&mut done as *mut usize),
        );
        let mut found = HWND(std::ptr::null_mut());
        let _ = uwm::EnumWindows(
            Some(find_worker_w),
            LPARAM(&mut found as *mut HWND as isize),
        );
        if !found.0.is_null() {
            Some(found)
        } else {
            Some(progman)
        }
    }
}

fn hud_metrics(cfg: &DesktopHudConf, hwnd: HWND) -> (i32, i32, i32, f32) {
    let scale = (hud_dpi(hwnd) as f32 / 96.0).max(1.0);
    let font_px = ((cfg.font_size.max(9) as f32) * scale).round() as i32;
    let pad = (8.0 * scale).round().max(6.0) as i32;
    let line_h = (font_px as f32 * 1.45).round() as i32;
    (pad, line_h, font_px, scale)
}

/// 用已选好字体的现有 HDC 量一段文本像素宽（零 GetDC/ReleaseDC 开销）
fn measure_text_dc(hdc: HDC, text: &str) -> i32 {
    unsafe {
        let w: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE::default();
        if GetTextExtentPoint32W(hdc, &w, &mut sz).as_bool() {
            sz.cx
        } else {
            0
        }
    }
}

// 窗口类名单调序号：热重载保留旧插件模块时，旧模块的类仍占用同名空间。
static CLASS_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

#[derive(Clone, Default)]
struct Metrics {
    cpu: f64,
    ram: f64,
    gpu: Option<f64>,
    vram: Option<f64>,
    /// CPU 实际频率（MHz，生产 cpu_mhz = 标称 × %ProcessorPerformance）
    cpu_freq: Option<f64>,
    /// GPU 实际频率（MHz，生产 AMD 走 ADL；本机 N 卡走 nvidia-smi，其余显示 -）
    gpu_freq: Option<f64>,
    /// 显存 已用/总量（字节，生产 VRAM 行 "1.3/12G" 的来源）
    vram_used: Option<u64>,
    vram_total: Option<u64>,
    /// 内存 已用/总量（字节）
    ram_used: Option<u64>,
    ram_total: Option<u64>,
}

fn screen_cpu(prev_idle: &mut (u64, u64, u64)) -> f64 {
    unsafe {
        let conv = |ft: windows::Win32::Foundation::FILETIME| -> u64 {
            ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
        };
        let mut i = windows::Win32::Foundation::FILETIME::default();
        let mut k = windows::Win32::Foundation::FILETIME::default();
        let mut u = windows::Win32::Foundation::FILETIME::default();
        if GetSystemTimes(
            Some(&mut i as *mut _),
            Some(&mut k as *mut _),
            Some(&mut u as *mut _),
        )
        .is_err()
        {
            return 0.0;
        }
        let (i2, k2, u2) = (conv(i), conv(k), conv(u));
        let (i1, k1, u1) = *prev_idle;
        *prev_idle = (i2, k2, u2);
        let dt = (k2.saturating_sub(k1)) as f64 + (u2.saturating_sub(u1)) as f64;
        let di = (i2.saturating_sub(i1)) as f64;
        if dt <= 0.0 {
            return 0.0;
        }
        ((dt - di) / dt * 100.0).clamp(0.0, 100.0)
    }
}

fn ram_usage() -> (f64, Option<u64>, Option<u64>) {
    unsafe {
        let mut ms = MEMORYSTATUSEX::default();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms).is_err() {
            return (0.0, None, None);
        }
        let total = ms.ullTotalPhys as u64;
        let used = total.saturating_sub(ms.ullAvailPhys as u64);
        ((ms.dwMemoryLoad as f64).clamp(0.0, 100.0), Some(used), Some(total))
    }
}

/// GPU 占用/显存（DXGI 显存 + PDH GPU 占用，AMD/N 卡通用，见 wbox_core::gpu）
/// 返回 (占用%, 显存%, 显存已用字节, 显存总量字节)
fn query_gpu(sampler: &mut wbox_core::gpu::GpuSampler) -> (Option<f64>, Option<f64>, Option<u64>, Option<u64>) {
    sampler.sample()
}

fn color_for(pct: f64, warn: u32, high: u32) -> COLORREF {
    // 对齐生产：>=high 红，>=warn 琥珀，否则白
    if pct >= high as f64 {
        HIGH
    } else if pct >= warn as f64 {
        WARN
    } else {
        FG
    }
}

struct HudState {
    cfg: Mutex<DesktopHudConf>,
    /// 运行期覆盖（data/hud.json prefs）：菜单/拖拽只改这里，config.json 是基础值
    prefs: Mutex<serde_json::Map<String, serde_json::Value>>,
    /// config.json 里面板显式写过的 desktop_hud 键（生产 v1.7.4 _panel_keys）：
    /// 这些键以 config 为准，prefs 不再覆盖——否则用户后来在面板改设置会被
    /// 悬浮窗菜单的历史选择挡住（「面板设置控制不了悬浮窗」）。
    panel_keys: Mutex<std::collections::HashSet<String>>,
    /// 缓存 merged effective()，减少每次采样/重绘重复 serialize DesktopHudConf
    effective_cfg: Mutex<Option<DesktopHudConf>>,
    dirty: AtomicBool,
    user_hidden: AtomicBool,
    app_dir: std::path::PathBuf,
    data_dir: std::path::PathBuf,
    in_game: AtomicBool,
    hidden: AtomicBool,
    starting: AtomicBool,
    stopping: AtomicBool,
    stop_wake: (Mutex<bool>, Condvar),
    watcher_alive: (Mutex<bool>, Condvar),
    cpu_prev: Mutex<(u64, u64, u64)>,
    metrics: Mutex<Metrics>,
    hwnd: Mutex<Option<isize>>,
    font: Mutex<Option<isize>>, // HFONT 缓存（对齐生产 _font）
    /// 当前 HFONT 的像素高度（DPI/字号变化时重建，对齐生产 _make_font 的 (px,dpi) 缓存）
    font_px: Mutex<i32>,
    bg_brush: Mutex<Option<isize>>, // HBRUSH 缓存（对齐生产 _bg_brush，避免每帧 CreateSolidBrush 泄漏）
    gpu: Mutex<wbox_core::gpu::GpuSampler>,
    cpu_base: Mutex<Option<f64>>,
    perf: Mutex<Option<wbox_core::gpu::SingleCounter>>,
    gpu_freq_cache: Mutex<(Option<f64>, Option<Instant>)>,
    /// AMD ADL 句柄（懒打开；失败留 None，右列就显示 “-”，与生产降级一致）
    adl: Mutex<Option<AdlClock>>,
    /// 上次尝试打开 ADL 的时刻（生产 RETRY_SEC=60 退避）
    adl_try: Mutex<Option<Instant>>,
    log: wbox_core::events::EventLog,
}

/// 读 data/hud.json（prefs 键级覆盖 + hidden）；读不到返回空。
/// v1.8.0 对齐：已删除的偏好键（gpu_select 等）从旧 hud.json 残留中剔除，
/// 下次落盘自然消失（生产 _migrate_prefs 的减法）。
fn load_hud_prefs(data_dir: &std::path::Path) -> (serde_json::Map<String, serde_json::Value>, bool) {
    let Ok(text) = std::fs::read_to_string(data_dir.join("hud.json")) else {
        return (serde_json::Map::new(), false);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (serde_json::Map::new(), false);
    };
    let mut prefs = v.get("prefs").and_then(|p| p.as_object()).cloned().unwrap_or_default();
    for k in ["hide_in_game", "gpu_select", "gpu_luid", "pct_decimals", "warn_percent", "high_percent"] {
        prefs.remove(k);
    }
    let hidden = v.get("hidden").and_then(|h| h.as_bool()).unwrap_or(false);
    (prefs, hidden)
}

/// config.json 里面板显式写过的 desktop_hud 键集合（生产 v1.7.4 _panel_keys）。
/// 判断「面板动过这一项」靠的是配置文件里真实存在的键，不是合并默认值后的
/// 段——合并过的段每个键都有值，区分不出用户改没改。
fn panel_keys_from_config(app_dir: &std::path::Path) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Ok(text) = std::fs::read_to_string(app_dir.join("config.json")) else {
        return out;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return out;
    };
    if let Some(seg) = v.get("desktop_hud").and_then(|s| s.as_object()) {
        out.extend(seg.keys().cloned());
    }
    out
}

/// 合并规则（纯函数，便于测试）：面板写过的键（panel_keys）以 config 基础值为准，
/// prefs 不覆盖；其余键 prefs 赢。prefs 为空或全被面板键挡住时直接返回基础值。
fn merge_prefs(
    base: DesktopHudConf,
    prefs: &serde_json::Map<String, serde_json::Value>,
    panel_keys: &std::collections::HashSet<String>,
) -> DesktopHudConf {
    let live: Vec<(&String, &serde_json::Value)> = prefs
        .iter()
        .filter(|(k, _)| !panel_keys.contains(*k))
        .collect();
    if live.is_empty() {
        return base;
    }
    let mut v = match serde_json::to_value(&base) {
        Ok(v) => v,
        Err(_) => return base,
    };
    if let Some(obj) = v.as_object_mut() {
        for (k, val) in live {
            obj.insert(k.clone(), val.clone());
        }
    }
    serde_json::from_value(v).unwrap_or(base)
}

/// 原子补丁写入 app_dir/config.json 的 desktop_hud 子段（以及可选顶层 desktop_hud_enabled）。
/// 只更新指定键，完整保留 config.json 内其它所有字段；文件不存在时静默跳过（单测无 config.json 场景）。
fn patch_config_desktop_hud(
    app_dir: &std::path::Path,
    hud_updates: &[(&str, serde_json::Value)],
    top_enabled: Option<bool>,
) {
    let cfg_path = app_dir.join("config.json");
    let Ok(text) = std::fs::read_to_string(&cfg_path) else { return };
    let Ok(mut root) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let Some(obj) = root.as_object_mut() else { return };
    if let Some(en) = top_enabled {
        obj.insert("desktop_hud_enabled".to_string(), serde_json::Value::Bool(en));
        if let Some(seg) = obj.get_mut("desktop_hud").and_then(|v| v.as_object_mut()) {
            if seg.contains_key("enabled") {
                seg.insert("enabled".to_string(), serde_json::Value::Bool(en));
            }
        }
    }
    if !hud_updates.is_empty() {
        let entry = obj
            .entry("desktop_hud".to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(serde_json::Map::new());
        }
        if let Some(seg) = entry.as_object_mut() {
            for (k, v) in hud_updates {
                seg.insert((*k).to_string(), v.clone());
            }
        }
    }
    if let Ok(pretty) = serde_json::to_string_pretty(&root) {
        let tmp = app_dir.join("config.json.hud.tmp");
        if std::fs::write(&tmp, pretty.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, &cfg_path);
        }
    }
}

/// 将单条菜单/拖拽修改直接同步到内存 DesktopHudConf，确保立即可见、不被 panel_keys 屏蔽
fn apply_key_to_conf(cfg: &mut DesktopHudConf, key: &str, value: &serde_json::Value) {
    match key {
        "show_cpu" => if let Some(b) = value.as_bool() { cfg.show_cpu = b; },
        "show_gpu" => if let Some(b) = value.as_bool() { cfg.show_gpu = b; },
        "show_vram" => if let Some(b) = value.as_bool() { cfg.show_vram = b; },
        "show_ram" => if let Some(b) = value.as_bool() { cfg.show_ram = b; },
        "show_cpu_freq" => if let Some(b) = value.as_bool() { cfg.show_cpu_freq = b; },
        "show_gpu_freq" => if let Some(b) = value.as_bool() { cfg.show_gpu_freq = b; },
        "pause_in_game" => if let Some(b) = value.as_bool() { cfg.pause_in_game = b; },
        "desktop_only" => if let Some(b) = value.as_bool() { cfg.desktop_only = b; },
        "click_through" => if let Some(b) = value.as_bool() { cfg.click_through = b; },
        "position" => if let Some(s) = value.as_str() { cfg.position = s.to_string(); },
        "refresh_ms" => if let Some(n) = value.as_u64() { cfg.refresh_ms = n.clamp(200, 10000) as u32; },
        _ => {}
    }
}

impl HudState {
    fn log(&self, msg: &str) {
        self.log.write("desktop_hud", msg);
    }

    fn signal_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        *lock_or(&self.stop_wake.0) = true;
        self.stop_wake.1.notify_all();
    }

    fn reset_stop(&self) {
        self.stopping.store(false, Ordering::SeqCst);
        *lock_or(&self.stop_wake.0) = false;
    }

    fn wait_watcher_exit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut alive = lock_or(&self.watcher_alive.0);
        while *alive {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, res) = self
                .watcher_alive
                .1
                .wait_timeout(alive, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            alive = guard;
            if res.timed_out() && *alive {
                return false;
            }
        }
        true
    }

    /// 基础 config + prefs 覆盖 = 生效配置。
    /// v1.7.4 对齐：面板写过的键（panel_keys）以 config 为准，prefs 不覆盖；
    /// 其余键仍是 prefs 赢（悬浮窗菜单/拖拽的运行期覆盖）。
    fn effective(&self) -> DesktopHudConf {
        if let Some(cached) = lock_or(&self.effective_cfg).as_ref() {
            return cached.clone();
        }
        let base = lock_or(&self.cfg).clone();
        let panel_keys = lock_or(&self.panel_keys).clone();
        let prefs = lock_or(&self.prefs);
        let eff = merge_prefs(base, &prefs, &panel_keys);
        *lock_or(&self.effective_cfg) = Some(eff.clone());
        eff
    }

    fn invalidate_effective(&self) {
        *lock_or(&self.effective_cfg) = None;
    }

    /// 菜单/拖拽改一项：
    /// R12 修复：同步更新内存 cfg + 写回 config.json + 立即落盘 data/hud.json，
    /// 彻底解决 config.json 已含该键时 panel_keys 屏蔽右键菜单、点菜单无反应的根因，
    /// 并保持右键菜单与 GUI 设置面板双向实时同步。
    fn set_pref(&self, key: &str, value: serde_json::Value) {
        if key == "hidden" {
            let hide = value.as_bool().unwrap_or(false);
            self.user_hidden.store(hide, Ordering::SeqCst);
            lock_or(&self.prefs).insert(key.to_string(), value);
            self.invalidate_effective();
            self.dirty.store(true, Ordering::SeqCst);
            self.persist();
            if hide {
                patch_config_desktop_hud(&self.app_dir, &[], Some(false));
            }
            self.refresh_window();
            return;
        }
        {
            let mut c = lock_or(&self.cfg);
            apply_key_to_conf(&mut c, key, &value);
        }
        lock_or(&self.panel_keys).remove(key);
        lock_or(&self.prefs).insert(key.to_string(), value.clone());
        self.invalidate_effective();
        self.dirty.store(true, Ordering::SeqCst);
        patch_config_desktop_hud(&self.app_dir, &[(key, value)], None);
        self.persist();
        self.refresh_window();
    }

    /// 拖拽结束后单次合并落盘 custom + (x, y)，只把 position="custom" 写入 config.json
    fn set_custom_pos(&self, x: i32, y: i32) {
        {
            let mut c = lock_or(&self.cfg);
            c.position = "custom".to_string();
        }
        lock_or(&self.panel_keys).remove("position");
        {
            let mut p = lock_or(&self.prefs);
            p.insert("position".to_string(), serde_json::json!("custom"));
            p.insert("x".to_string(), serde_json::json!(x));
            p.insert("y".to_string(), serde_json::json!(y));
        }
        self.invalidate_effective();
        self.dirty.store(true, Ordering::SeqCst);
        patch_config_desktop_hud(
            &self.app_dir,
            &[("position", serde_json::json!("custom"))],
            None,
        );
        self.persist();
        self.refresh_window();
    }

    fn reset_prefs(&self) {
        lock_or(&self.prefs).clear();
        lock_or(&self.panel_keys).clear();
        self.user_hidden.store(false, Ordering::SeqCst);
        let def = DesktopHudConf::default();
        {
            let mut c = lock_or(&self.cfg);
            let was_enabled = c.enabled;
            *c = def.clone();
            c.enabled = was_enabled;
        }
        self.invalidate_effective();
        patch_config_desktop_hud(
            &self.app_dir,
            &[
                ("show_cpu", serde_json::json!(def.show_cpu)),
                ("show_gpu", serde_json::json!(def.show_gpu)),
                ("show_vram", serde_json::json!(def.show_vram)),
                ("show_ram", serde_json::json!(def.show_ram)),
                ("show_cpu_freq", serde_json::json!(def.show_cpu_freq)),
                ("show_gpu_freq", serde_json::json!(def.show_gpu_freq)),
                ("pause_in_game", serde_json::json!(def.pause_in_game)),
                ("desktop_only", serde_json::json!(def.desktop_only)),
                ("click_through", serde_json::json!(def.click_through)),
                ("position", serde_json::json!(def.position)),
                ("refresh_ms", serde_json::json!(def.refresh_ms)),
            ],
            None,
        );
        self.dirty.store(true, Ordering::SeqCst);
        self.persist();
        self.refresh_window();
        self.log("桌面监控偏好已恢复默认（清空 data/hud.json prefs 并同步 config.json）");
    }

    /// 任何线程安全触发窗口刷新：投递 WM_APP_REFRESH 到窗口线程统一执行样式/定位/显隐
    fn refresh_window(&self) {
        let Some(h) = *lock_or(&self.hwnd) else { return };
        let hwnd = HWND(h as *mut core::ffi::c_void);
        unsafe {
            let _ = uwm::PostMessageW(Some(hwnd), WM_APP_REFRESH, WPARAM(0), LPARAM(0));
        }
    }

    /// 窗口线程内执行 prefs 变化后的样式、显隐、定位与重绘
    fn apply_window_refresh(&self, hwnd: HWND) {
        let cfg = self.effective();
        unsafe {
            let ex = uwm::GetWindowLongPtrW(hwnd, uwm::GWL_EXSTYLE);
            let mut ex = uwm::WINDOW_EX_STYLE(ex as u32);
            if cfg.click_through {
                ex |= uwm::WS_EX_TRANSPARENT;
            } else {
                ex = uwm::WINDOW_EX_STYLE(ex.0 & !uwm::WS_EX_TRANSPARENT.0);
            }
            uwm::SetWindowLongPtrW(hwnd, uwm::GWL_EXSTYLE, ex.0 as isize);
            if !cfg.enabled || self.user_hidden.load(Ordering::SeqCst) {
                let _ = uwm::ShowWindow(hwnd, uwm::SW_HIDE);
            } else if !self.hidden.load(Ordering::SeqCst) {
                let _ = uwm::ShowWindow(hwnd, uwm::SW_SHOW);
            } else {
                let _ = uwm::ShowWindow(hwnd, uwm::SW_HIDE);
            }
        }
        self.place(hwnd);
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        lock_or(&self.gpu).set_select("auto");
    }

    /// 落盘 data/hud.json（on_tick 调用，对齐生产批量持久化）
    fn persist(&self) {
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let prefs = lock_or(&self.prefs).clone();
        let doc = serde_json::json!({
            "prefs": prefs,
            "hidden": self.user_hidden.load(Ordering::SeqCst),
        });
        let _ = std::fs::create_dir_all(&self.data_dir);
        let tmp = self.data_dir.join("hud.json.tmp");
        let dst = self.data_dir.join("hud.json");
        if std::fs::write(&tmp, doc.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &dst);
        }
    }

    /// GPU 频率（生产 hud_metrics 顺序：有 N 卡先问 nvidia-smi，AMD 走 ADL PMLog）。
    /// 两条都不可用返回 None → 右列 “-”，与正式版降级表现一致。
    fn gpu_clock_mhz(&self) -> Option<f64> {
        if let Some(v) = nvidia_clock_mhz() {
            return Some(v);
        }
        unsafe {
            let mut adl = lock_or(&self.adl);
            if adl.is_none() {
                let mut tried = lock_or(&self.adl_try);
                if let Some(at) = *tried {
                    // 生产 RETRY_SEC=60：失败后一分钟内不重试（驱动更新/睡眠恢复后自愈）
                    if at.elapsed() < Duration::from_secs(60) {
                        return None;
                    }
                }
                *tried = Some(Instant::now());
                *adl = AdlClock::open();
                if adl.is_none() {
                    self.log("ADL 打不开（atiadlxx.dll 或 PMLog 不可用）：GPU 频率列显示 “-”");
                    return None;
                }
            }
            adl.as_ref().and_then(|a| a.mhz())
        }
    }

    fn sample(&self) {
        // 全程在局部变量完成 PDH/DXGI/ADL/nvidia-smi 采样，避免持 metrics 锁阻塞 UI WM_PAINT
        let cfg = self.effective();
        let cpu = {
            let mut prev = lock_or(&self.cpu_prev);
            screen_cpu(&mut prev)
        };
        let (ram, ram_used, ram_total) = ram_usage();
        let (gpu, vram, vram_used, vram_total) = {
            let mut sampler = lock_or(&self.gpu);
            query_gpu(&mut sampler)
        };
        let mut cpu_freq = None;
        if cfg.show_cpu_freq {
            // 生产 hud_metrics：注册表 ~MHz × PDH % Processor Performance
            let base_opt = {
                let mut base = lock_or(&self.cpu_base);
                if base.is_none() {
                    *base = nominal_cpu_mhz();
                }
                *base
            };
            if let Some(b) = base_opt {
                let mut perf = lock_or(&self.perf);
                if perf.is_none() {
                    *perf = wbox_core::gpu::SingleCounter::new(r"\Processor Information(_Total)\% Processor Performance");
                }
                if let Some(sc) = perf.as_mut() {
                    if let Some(v) = sc.value() {
                        cpu_freq = Some(b * v / 100.0);
                    }
                }
            }
        }
        let gpu_freq = if cfg.show_gpu_freq {
            let expired = {
                let cache = lock_or(&self.gpu_freq_cache);
                cache.1.map(|t| t.elapsed() > Duration::from_secs(2)).unwrap_or(true)
            };
            if expired {
                let freq = self.gpu_clock_mhz();
                let mut cache = lock_or(&self.gpu_freq_cache);
                cache.0 = freq;
                cache.1 = Some(Instant::now());
                freq
            } else {
                lock_or(&self.gpu_freq_cache).0
            }
        } else {
            None
        };
        {
            let mut m = lock_or(&self.metrics);
            m.cpu = cpu;
            m.ram = ram;
            m.ram_used = ram_used;
            m.ram_total = ram_total;
            m.gpu = gpu;
            m.vram = vram;
            m.vram_used = vram_used;
            m.vram_total = vram_total;
            m.cpu_freq = cpu_freq;
            m.gpu_freq = gpu_freq;
        }
        // 采样第 3 拍再记一次 GPU 后端诊断（第 1 拍是 PDH 预热，第 2 拍才有 delta）
        {
            static DIAG_N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = DIAG_N.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                let diag = lock_or(&self.gpu).diagnostics();
                self.log(&format!("GPU 采样诊断: gpu={:?} vram={:?} {}", gpu, vram, diag));
            }
        }
    }

    fn ensure_font(&self, fpx: i32) {
        let mut cur = lock_or(&self.font_px);
        if *cur != fpx {
            if let Some(old) = lock_or(&self.font).take() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(old as *mut core::ffi::c_void));
                }
            }
            *lock_or(&self.font) = make_font(fpx);
            *cur = fpx;
        }
    }

    fn desired_size(&self, hwnd: HWND, cfg: &DesktopHudConf) -> (i32, i32) {
        let (pad, line_h, fpx, _scale) = hud_metrics(cfg, hwnd);
        self.ensure_font(fpx);
        let font = *lock_or(&self.font);
        let lines = self.build_lines(cfg);
        let cells = hud_cells(hwnd, font, &lines, pad);
        let w = (cells.total + pad * 2).max(80);
        let h = line_h * cells.rows as i32 + pad * 2;
        (w, h)
    }

    /// 按配置把窗口放到目标位置（八位置 + 拖拽 custom）
    /// v0.6.2：HUD 线程改成 per-monitor DPI aware（SetThreadDpiAwarenessContext），
    /// GDI 文字直接按 144dpi 光栅，不再被 DWM 按 1.5 倍位图拉伸（这是"糊"的根因）；
    /// 坐标系随之统一成物理像素，GetMonitorInfoW / SetWindowPos 不再需要折算。
    fn place(&self, hwnd: HWND) {
        let cfg = self.effective();
        unsafe {
            // v0.7.6：先自证线程 DPI 上下文。若这里是 unaware（SM_CXSCREEN 返回虚拟化后的
            // 2560 而不是物理 3840），GetMonitorInfo 也会返回虚拟化坐标，窗口就会被
            // DWM 按 1.5 倍位图拉伸——真机表现是「HUD 字比正式版大一号、发虚」。
            let prev_ctx = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let (sm_w, sm_h) = (
                windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                    windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN),
                windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                    windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN),
            );
            let (pad, line_h, fpx, scale) = hud_metrics(&cfg, hwnd);
            self.log(&format!("HUD DPI 自证: prev_ctx={:?} screen={}x{}", prev_ctx, sm_w, sm_h));
            // 字体随 DPI / font_size 变化重建
            self.ensure_font(fpx);
            let font = *lock_or(&self.font);
            // v0.7.2：三列固定格位（标签格 / 占用格右对齐 / 副列格），
            // 不再靠 %-4s 的空格撑列——比例字体或回退字体下空格宽度与数字不等，
            // 用空格对齐会随位数抖动，屏幕上就是"数值列参差"。
            let cells = hud_cells(hwnd, font, &self.build_lines(&cfg), pad);
            let w = (cells.total + pad * 2).max(80);
            let h = line_h * cells.rows as i32 + pad * 2;
            let work = monitor_work_area(hwnd);
            let margin = ((cfg.margin.max(0) as f32) * scale).round() as i32;
            let ax = work.left;
            let ay = work.top;
            let vw = work.right - work.left;
            let vh = work.bottom - work.top;
            self.log(&format!(
                "HUD 定位: work={}x{}+{},{} scale={:.2} pos={} dpi={} size={}x{} font={}px",
                vw, vh, ax, ay, scale, cfg.position, hud_dpi(hwnd), w, h, fpx
            ));
            let (mut x, mut y) = if cfg.position == "custom" {
                let p = lock_or(&self.prefs);
                let px = p.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let py = p.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                // 整体屏外回收（生产 hud_overlay 回收逻辑）
                if px + w <= ax || px >= ax + vw || py + h <= ay || py >= ay + vh {
                    (ax + vw - w - margin, ay + margin)
                } else {
                    (px, py)
                }
            } else {
                match cfg.position.as_str() {
                    "top-left" => (ax + margin, ay + margin),
                    "top-right" => (ax + vw - w - margin, ay + margin),
                    "bottom-left" => (ax + margin, ay + vh - h - margin),
                    "bottom-right" => (ax + vw - w - margin, ay + vh - h - margin),
                    "top-center" => (ax + (vw - w) / 2, ay + margin),
                    "bottom-center" => (ax + (vw - w) / 2, ay + vh - h - margin),
                    "left-center" => (ax + margin, ay + (vh - h) / 2),
                    "right-center" => (ax + vw - w - margin, ay + (vh - h) / 2),
                    _ => (ax + vw - w - margin, ay + margin),
                }
            };
            // 生产 desktop_only=true：HUD 沉到 Z 序底部，绝不遮挡其他窗口；关闭时始终置顶
            let style_bits = uwm::GetWindowLongPtrW(hwnd, uwm::GWL_STYLE) as u32;
            let is_child = (style_bits & uwm::WS_CHILD.0) != 0;
            if cfg.desktop_only {
                if is_child {
                    if let Some(parent) = find_desktop_workerw() {
                        let cur = uwm::GetParent(hwnd)
                            .ok()
                            .unwrap_or(HWND(std::ptr::null_mut()));
                        if cur != parent {
                            let _ = uwm::SetParent(hwnd, Some(parent));
                        }
                        // 子窗坐标相对父窗原点；WorkerW 跨虚拟屏幕，原点未必 (0,0)
                        let mut pr = RECT::default();
                        if uwm::GetWindowRect(parent, &mut pr).is_ok() {
                            x -= pr.left;
                            y -= pr.top;
                        }
                        let _ = uwm::SetWindowPos(
                            hwnd,
                            // 挂成 WorkerW 子窗后不能传 HWND_NOTOPMOST（顶层窗口专用，
                            // 会对子窗失败并留下初始 160x54@0,0）；生产 _reposition 同样传 None。
                            None,
                            x,
                            y,
                            w,
                            h,
                            uwm::SWP_NOACTIVATE,
                        );
                    } else {
                        // 找不到桌面层时退回旧行为：沉到 Z 序底部，至少不遮挡应用窗口
                        let _ = uwm::SetWindowPos(
                            hwnd,
                            Some(uwm::HWND_BOTTOM),
                            x,
                            y,
                            w,
                            h,
                            uwm::SWP_NOACTIVATE,
                        );
                    }
                } else {
                    // 子窗创建失败/关闭桌面层时的回退：顶层 + HWND_BOTTOM。
                    // 顶层分层窗能保留 LWA_ALPHA（WorkerW 事后再挂会变不透明）。
                    if let Ok(cur) = uwm::GetParent(hwnd) {
                        if !cur.0.is_null() {
                            let _ = uwm::SetParent(hwnd, None);
                        }
                    }
                    let ex_bits = uwm::GetWindowLongPtrW(hwnd, uwm::GWL_EXSTYLE) as u32;
                    if (ex_bits & uwm::WS_EX_TOPMOST.0) != 0 {
                        let _ = uwm::SetWindowLongPtrW(
                            hwnd,
                            uwm::GWL_EXSTYLE,
                            (ex_bits & !uwm::WS_EX_TOPMOST.0) as isize,
                        );
                    }
                    let _ = uwm::SetWindowPos(
                        hwnd,
                        Some(uwm::HWND_BOTTOM),
                        x,
                        y,
                        w,
                        h,
                        uwm::SWP_NOACTIVATE | uwm::SWP_FRAMECHANGED,
                    );
                }
            } else {
                if is_child {
                    // 从 WorkerW 子窗切回顶层置顶：清 WS_CHILD、补 WS_POPUP。
                    let new_style = (style_bits & !uwm::WS_CHILD.0) | uwm::WS_POPUP.0;
                    let _ = uwm::SetWindowLongPtrW(hwnd, uwm::GWL_STYLE, new_style as isize);
                }
                if let Ok(cur) = uwm::GetParent(hwnd) {
                    if !cur.0.is_null() {
                        let _ = uwm::SetParent(hwnd, None);
                    }
                }
                let _ = uwm::SetWindowPos(
                    hwnd,
                    Some(uwm::HWND_TOPMOST),
                    x,
                    y,
                    w,
                    h,
                    uwm::SWP_NOACTIVATE | uwm::SWP_FRAMECHANGED,
                );
            }
            // 不透明度（生产 hud_overlay._apply_prefs：先 _sync_parent(WorkerW)，再设 LWA_ALPHA）
            // 早于 SetParent/SetWindowPos 设置时，挂载后的窗口可能保留不透明合成；挂载后重设一次。
            let alpha = cfg.opacity.clamp(40, 255) as u8;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, uwm::LWA_ALPHA);
            // 回读真实矩形：若实际尺寸 ≈ 请求 × dpi/96，说明线程上下文仍是 unaware，
            // 窗口正被 DWM 位图放大（这条日志是「显示有问题」的判据）
            let mut got = windows::Win32::Foundation::RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut got);
            self.log(&format!(
                "HUD 实测矩形: req={}x{} at {},{} → got={}x{} at {},{}",
                w, h, x, y,
                got.right - got.left, got.bottom - got.top, got.left, got.top
            ));
        }
    }

    /// 生产 hud_overlay._build_lines 的 1:1 实现：固定四行，频率/容量是同一行的副列，
    /// 不再单独占行（show_cpu_freq/show_gpu_freq 只影响行内尾巴）。
    /// v0.7.2：返回 (标签, 占用文本, 副列文本, 阈值%)，占用与副列分列绘制，
    /// 保证四行的 % 右缘、副列起始 x 完全一致（此前合成一条字符串用空格分隔）。
    fn build_lines(&self, cfg: &DesktopHudConf) -> Vec<(&'static str, String, Option<String>, Option<f64>)> {
        let m = lock_or(&self.metrics).clone();
        // v1.8.0 对齐：pct_decimals 已删，整数百分比钉死
        // 生产 pct()：None → "  -"；否则 "%3d%%"
        let pct = |v: Option<f64>| -> String {
            match v {
                None => "  -".to_string(),
                Some(x) => format!("{:3}%", x.round() as i64),
            }
        };
        // 生产 ghz()：MHz → "4.0G"
        let ghz = |mhz: Option<f64>| -> String {
            match mhz {
                Some(v) if v > 0.0 => format!("{:.1}G", v / 1000.0),
                _ => "-".to_string(),
            }
        };
        let gib = |b: Option<u64>, one_dec: bool| -> String {
            match b {
                Some(v) if one_dec => format!("{:.1}", v as f64 / 1_073_741_824.0),
                Some(v) => format!("{:.0}", v as f64 / 1_073_741_824.0),
                None => "-".to_string(),
            }
        };
        let mut out: Vec<(&'static str, String, Option<String>, Option<f64>)> = Vec::new();
        if cfg.show_cpu {
            let mut extra = None;
            if cfg.show_cpu_freq {
                extra = Some(ghz(m.cpu_freq));
            }
            out.push(("CPU", pct(Some(m.cpu)), extra, Some(m.cpu)));
        }
        if cfg.show_gpu {
            let mut extra = None;
            if cfg.show_gpu_freq {
                extra = Some(ghz(m.gpu_freq));
            }
            out.push(("GPU", pct(m.gpu), extra, m.gpu));
        }
        if cfg.show_vram {
            let detail = format!("{}/{}G", gib(m.vram_used, true), gib(m.vram_total, false));
            out.push(("VRAM", pct(m.vram), Some(detail), m.vram));
        }
        if cfg.show_ram {
            let detail = format!("{}/{}G", gib(m.ram_used, true), gib(m.ram_total, false));
            out.push(("RAM", pct(Some(m.ram)), Some(detail), Some(m.ram)));
        }
        if out.is_empty() {
            out.push(("HUD", "(no items)".to_string(), None, None));
        }
        out
    }
}

/// 三列固定格位（v0.7.2）：标签格宽、占用格宽（右对齐）、副列格宽，
/// 每行按同一条基线绘制，不依赖空格宽度，比例字体/回退字体也不会参差。
/// v1.8.2 对齐：副列（频率/容量）统一右对齐到最宽行的右缘。
struct HudCells {
    label_w: i32,
    pct_w: i32,
    gap: i32,
    extra_w: i32,
    total: i32,
    rows: usize,
}

/// 采样刷新时是否需要重新布局：文本变宽立即扩容（避免右缘裁切）；
/// 行数或 DPI 导致高度变化时同步调整；宽度变窄不回缩，防止数字位数波动引起左右抖动。
fn should_relayout(cur_w: i32, cur_h: i32, need_w: i32, need_h: i32) -> bool {
    need_w > cur_w || need_h != cur_h
}

fn hud_cells_dc(
    hdc: HDC,
    lines: &[(&'static str, String, Option<String>, Option<f64>)],
    pad: i32,
) -> HudCells {
    let label_w = measure_text_dc(hdc, "VRAM ").max(pad);
    let gap = measure_text_dc(hdc, "  ");
    let mut pct_w = 0;
    let mut extra_w = 0;
    for (_, pct, extra, _) in lines {
        pct_w = pct_w.max(measure_text_dc(hdc, pct));
        if let Some(e) = extra {
            extra_w = extra_w.max(measure_text_dc(hdc, e));
        }
    }
    let total = label_w + pct_w + gap + extra_w;
    HudCells { label_w, pct_w, gap, extra_w, total, rows: lines.len() }
}

fn hud_cells(
    hwnd: HWND,
    font: Option<isize>,
    lines: &[(&'static str, String, Option<String>, Option<f64>)],
    pad: i32,
) -> HudCells {
    unsafe {
        let hdc = GetDC(Some(hwnd));
        if hdc.is_invalid() {
            return HudCells { label_w: pad, pct_w: 0, gap: 0, extra_w: 0, total: pad, rows: lines.len() };
        }
        let mut old = None;
        if let Some(f) = font {
            old = Some(SelectObject(hdc, HGDIOBJ(f as *mut core::ffi::c_void)));
        }
        let cells = hud_cells_dc(hdc, lines, pad);
        if let Some(o) = old {
            SelectObject(hdc, o);
        }
        ReleaseDC(Some(hwnd), hdc);
        cells
    }
}

/// 注册表 ~MHz（生产 hud_metrics._nominal_mhz）
fn monitor_work_area(hwnd: HWND) -> RECT {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO::default();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            mi.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1080 }
        }
    }
}

fn applied_dpi() -> u32 {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    unsafe {
        let sub_w = to_wide("Control Panel\\Desktop\\WindowMetrics");
        let key_w = to_wide("AppliedDPI");
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(sub_w.as_ptr()),
            PCWSTR::from_raw(key_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if rc.is_ok() && val > 0 { val } else { 96 }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 标称频率（注册表 HKLM\HARDWARE\...\0 的 `~MHz`）。
/// v0.6.2：原来起 `reg.exe` 子进程读，没带 CREATE_NO_WINDOW，
/// 每秒采样一次就闪一个黑框（用户实测桌面一直在闪）；改为进程内 RegGetValueW，
/// 不再创建任何窗口，也省掉每秒一次进程创建。
fn nominal_cpu_mhz() -> Option<f64> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    unsafe {
        let sub_w = to_wide("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0");
        let key_w = to_wide("~MHz");
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR::from_raw(sub_w.as_ptr()),
            PCWSTR::from_raw(key_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if rc.is_ok() && val > 0 { Some(val as f64) } else { None }
    }
}

/// N 卡当前 SM 频率（无 N 卡返回 None，行显示 --）
/// CREATE_NO_WINDOW：nvidia-smi 是控制台程序，不加这个每 2 秒闪一次黑框
// ---------------- GPU 频率：AMD ADL（对齐生产 hud_metrics.AdlClock） ----------------
//
// 生产口径（desktop_hud/hud_metrics.py:684 起）：
//   1. 先 ADL2_New_QueryPMLogData_Get 取 PMLOG_CLK_GFXCLK（Navi/RDNA 起，值已是 MHz）；
//   2. PMLog 不可用则回退 ADL2_Overdrive5_CurrentActivity_Get.iEngineClock/100；
//   3. 两条都失败 → None → 界面显示 “-”。
// 本机是 AMD 12G，此前没接 ADL，右列一直 “-”，而正式版是 “0.1G”，这就是「显示不对」。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AdlSensor {
    supported: i32,
    value: i32,
}

const ADL_PMLOG_MAX_SENSORS: usize = 256;
const PMLOG_CLK_GFXCLK: usize = 1;

#[repr(C)]
struct AdlPmLog {
    size: i32,
    sensors: [AdlSensor; ADL_PMLOG_MAX_SENSORS],
}

type AdlAlloc = unsafe extern "C" fn(i32) -> *mut core::ffi::c_void;
type FnAdlCreate = unsafe extern "C" fn(AdlAlloc, i32, *mut *mut core::ffi::c_void) -> i32;
type FnAdlDestroy = unsafe extern "C" fn(*mut core::ffi::c_void) -> i32;
type FnAdlNum = unsafe extern "C" fn(*mut core::ffi::c_void, *mut i32) -> i32;
type FnAdlActive = unsafe extern "C" fn(*mut core::ffi::c_void, i32, *mut i32) -> i32;
type FnAdlPm = unsafe extern "C" fn(*mut core::ffi::c_void, i32, *mut AdlPmLog) -> i32;
type MallocFn = unsafe extern "C" fn(usize) -> *mut core::ffi::c_void;

static MSVCRT_MALLOC: std::sync::OnceLock<MallocFn> = std::sync::OnceLock::new();

/// 生产把 malloc 交给 msvcrt（atiadlxx 与它同一套 CRT）。返回的块由驱动侧释放，
/// 所以这里必须是 CRT 的 malloc，不能用 Rust 全局分配器。
unsafe extern "C" fn adl_alloc(size: i32) -> *mut core::ffi::c_void {
    match MSVCRT_MALLOC.get() {
        Some(f) => f(size.max(1) as usize),
        None => core::ptr::null_mut(),
    }
}

struct AdlClock {
    lib: windows::Win32::Foundation::HMODULE,
    ctx: *mut core::ffi::c_void,
    destroy: Option<FnAdlDestroy>,
    idx: i32,
    pm: FnAdlPm,
}
unsafe impl Send for AdlClock {}

impl Drop for AdlClock {
    fn drop(&mut self) {
        unsafe {
            if let Some(d) = self.destroy {
                let ctx = self.ctx;
                if !ctx.is_null() {
                    self.ctx = core::ptr::null_mut();
                    let _ = d(ctx);
                }
            }
            if !self.lib.is_invalid() {
                let _ = windows::Win32::Foundation::FreeLibrary(self.lib);
            }
        }
    }
}

impl AdlClock {
    unsafe fn open() -> Option<AdlClock> {
        use windows::Win32::Foundation::FreeLibrary;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let adl_w = wide("atiadlxx.dll");
        let crt_w = wide("msvcrt.dll");
        let lib = LoadLibraryW(PCWSTR::from_raw(adl_w.as_ptr())).ok()?;
        if MSVCRT_MALLOC.get().is_none() {
            if let Ok(m) = LoadLibraryW(PCWSTR::from_raw(crt_w.as_ptr())) {
                let p = GetProcAddress(m, windows::core::s!("malloc"));
                if let Some(f) = p {
                    let f: MallocFn = core::mem::transmute(f);
                    let _ = MSVCRT_MALLOC.set(f);
                }
            }
        }
        let create_p = GetProcAddress(lib, windows::core::s!("ADL2_Main_Control_Create"));
        if create_p.is_none() {
            let _ = FreeLibrary(lib);
            return None;
        }
        let destroy: Option<FnAdlDestroy> =
            GetProcAddress(lib, windows::core::s!("ADL2_Main_Control_Destroy"))
                .map(|p| core::mem::transmute(p));
        let create: FnAdlCreate = core::mem::transmute(create_p);
        let mut ctx: *mut core::ffi::c_void = core::ptr::null_mut();
        let rc = create(adl_alloc, 1, &mut ctx);
        if rc != 0 || ctx.is_null() {
            let _ = FreeLibrary(lib);
            return None;
        }
        let cleanup = |c: *mut core::ffi::c_void| {
            if let Some(d) = destroy {
                if !c.is_null() {
                    let _ = d(c);
                }
            }
            let _ = FreeLibrary(lib);
        };
        let num_p = GetProcAddress(lib, windows::core::s!("ADL2_Adapter_NumberOfAdapters_Get"));
        let act_p = GetProcAddress(lib, windows::core::s!("ADL2_Adapter_Active_Get"));
        let pm_p = GetProcAddress(lib, windows::core::s!("ADL2_New_QueryPMLogData_Get"));
        if num_p.is_none() || act_p.is_none() || pm_p.is_none() {
            cleanup(ctx);
            return None;
        }
        let num_fn: FnAdlNum = core::mem::transmute(num_p);
        let act_fn: FnAdlActive = core::mem::transmute(act_p);
        let mut num = 0i32;
        if num_fn(ctx, &mut num) != 0 || num <= 0 {
            cleanup(ctx);
            return None;
        }
        let mut idx = -1i32;
        for i in 0..num.min(16) {
            let mut active = 0i32;
            if act_fn(ctx, i, &mut active) == 0 && active != 0 {
                idx = i;
                break;
            }
        }
        if idx < 0 {
            cleanup(ctx);
            return None;
        }
        let pm: FnAdlPm = core::mem::transmute(pm_p);
        Some(AdlClock { lib, ctx, destroy, idx, pm })
    }

    unsafe fn mhz(&self) -> Option<f64> {
        let mut buf = AdlPmLog {
            size: core::mem::size_of::<AdlPmLog>() as i32,
            sensors: [AdlSensor::default(); ADL_PMLOG_MAX_SENSORS],
        };
        if (self.pm)(self.ctx, self.idx, &mut buf) == 0 {
            let s = buf.sensors[PMLOG_CLK_GFXCLK];
            if s.supported != 0 && s.value > 0 && s.value < 10000 {
                return Some(s.value as f64);
            }
        }
        None
    }
}


fn nvidia_clock_mhz() -> Option<f64> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // 0=未知, 1=存在, 2=不存在(NotFound)，无 N 卡机器进程期仅探测一次
    static NVIDIA_SMI_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    if NVIDIA_SMI_STATE.load(Ordering::Relaxed) == 2 {
        return None;
    }
    let out = match std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=clocks.sm", "--format=csv,noheader,nounits"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) => {
            NVIDIA_SMI_STATE.store(1, Ordering::Relaxed);
            o
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            NVIDIA_SMI_STATE.store(2, Ordering::Relaxed);
            return None;
        }
        Err(_) => return None,
    };
    if !out.status.success() { return None; }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().and_then(|l| l.trim().parse::<f64>().ok())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// 等宽字体 Consolas（对齐生产 _make_font），px 像素高度
fn make_font(px: i32) -> Option<isize> {
    unsafe {
        let name_w = wide("Consolas");
        let h = CreateFontW(
            -px,                                            // 像素高度（负值=字符高度）
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (FIXED_PITCH.0 as u32) | (FF_MODERN.0 as u32), // 等宽 + modern
            PCWSTR::from_raw(name_w.as_ptr()),
        );
        if h.is_invalid() {
            None
        } else {
            Some(h.0 as isize)
        }
    }
}

fn draw(hwnd: HWND, state: &Arc<HudState>) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }
        let cfg = state.effective();
        let (pad, line_h, _fpx, _scale) = hud_metrics(&cfg, hwnd);
        let mut rect = RECT::default();
        let _ = uwm::GetClientRect(hwnd, &mut rect);
        // 背景对齐生产 _BG：缓存 brush（生产 _bg_brush），每帧 CreateSolidBrush 会泄漏 GDI 句柄
        let brush_handle = {
            let mut guard = lock_or(&state.bg_brush);
            if guard.is_none() {
                let b = CreateSolidBrush(BG);
                *guard = Some(b.0 as isize);
            }
            windows::Win32::Graphics::Gdi::HBRUSH(guard.unwrap() as *mut core::ffi::c_void)
        };
        let _ = FillRect(hdc, &rect, brush_handle);
        let _ = SetBkMode(hdc, TRANSPARENT);
        // 等宽字体（对齐生产）
        let font = *lock_or(&state.font);
        let mut old_font = None;
        if let Some(f) = font {
            let h = HGDIOBJ(f as *mut core::ffi::c_void);
            old_font = Some(SelectObject(hdc, h));
        }
        let mut y = pad;
        let lines = state.build_lines(&cfg);
        // 三列格位直接复用 BeginPaint 的 hdc（已选好字体），避免逐格反复 GetDC/ReleaseDC
        let cells = hud_cells_dc(hdc, &lines, pad);
        let x_pct_right = pad + cells.label_w + cells.pct_w;
        let x_extra = x_pct_right + cells.gap;
        // v1.8.1/1.8.2 对齐：容量列与频率列统一右对齐到最宽副列的右缘。
        // 若窗口曾因更长数值扩过宽，右缘以 (rect.right - pad) 保持左右内边距对称。
        let x_extra_right = (rect.right - pad).max(x_extra + cells.extra_w);
        // 生产 _paint：标签暗色 + 数值亮色；颜色只按 pv（占用%）判阈值，
        // 频率/容量只是同一行的副列，跟着行的颜色走
        for (label, pct, extra, pv) in lines {
            let _ = SetTextColor(hdc, DIM);
            let lw: Vec<u16> = label.encode_utf16().collect();
            let _ = TextOutW(hdc, pad, y, &lw);
            let col = match pv {
                // v1.8.0 对齐：阈值钉死 WARN=70 / HIGH=90（生产 hud_overlay 常量）
                Some(v) => color_for(v, 70, 90),
                None => FG,
            };
            let _ = SetTextColor(hdc, col);
            // 占用格右对齐：个位数与三位数右缘落在同一像素列
            let pw = measure_text_dc(hdc, &pct);
            let pcts: Vec<u16> = pct.encode_utf16().collect();
            let _ = TextOutW(hdc, x_pct_right - pw, y, &pcts);
            if let Some(e) = extra {
                let ew_px = measure_text_dc(hdc, &e);
                let ew: Vec<u16> = e.encode_utf16().collect();
                let x = x_extra_right - ew_px;
                let _ = TextOutW(hdc, x, y, &ew);
            }
            y += line_h;
        }
        if let Some(o) = old_font {
            SelectObject(hdc, o);
        }
        let _ = EndPaint(hwnd, &ps);
        // 不在这里 InvalidateRect：WM_TIMER 已负责节拍重绘，这里再 invalidate 会无限重绘循环
    }
}

thread_local! {
    static HUD: RefCell<Option<Arc<HudState>>> = RefCell::new(None);
}

// 右键菜单命令 id（对齐生产 hud_overlay 菜单结构）
const M_SHOW: [usize; 6] = [1001, 1002, 1003, 1004, 1005, 1006];
const M_SHOW_KEYS: [&str; 6] = ["show_cpu", "show_gpu", "show_vram", "show_ram", "show_cpu_freq", "show_gpu_freq"];
const M_SHOW_LABELS: [&str; 6] = ["处理器占用", "显卡占用", "显存占用", "内存占用", "处理器频率", "显卡频率"];
const M_PAUSE: usize = 1011;
const M_DESKTOP_ONLY: usize = 1012;
const M_CLICK_THROUGH: usize = 1013;
const M_POS: usize = 1100;
const M_DIAG: usize = 1200;
const M_OPEN_CFG: usize = 1201;
const M_RESET: usize = 1202;
const M_CLOSE: usize = 1203;
const POS_KEYS: [&str; 8] = [
    "top-right", "top-left", "bottom-right", "bottom-left",
    "top-center", "bottom-center", "left-center", "right-center",
];
const POS_LABELS: [&str; 8] = ["右上", "左上", "右下", "左下", "顶部", "底部", "左侧", "右侧"];

/// 右键菜单：显示勾选 + 行为开关 + 目标显卡/位置子菜单 + 诊断/配置/恢复/关闭
unsafe fn show_menu(hwnd: HWND, state: &Arc<HudState>, x: i32, y: i32) {
    let cfg = state.effective();
    let Ok(menu) = uwm::CreatePopupMenu() else { return };
    let ck = |on: bool| if on { uwm::MF_CHECKED } else { uwm::MF_UNCHECKED };
    let flags = |on: bool| uwm::MF_STRING | ck(on);
    let show_vals = [cfg.show_cpu, cfg.show_gpu, cfg.show_vram, cfg.show_ram, cfg.show_cpu_freq, cfg.show_gpu_freq];
    for i in 0..6 {
        let _ = uwm::AppendMenuW(menu, flags(show_vals[i]), M_SHOW[i], PCWSTR::from_raw(wide(M_SHOW_LABELS[i]).as_ptr()));
    }
    let _ = uwm::AppendMenuW(menu, uwm::MF_SEPARATOR, 0, PCWSTR::null());
    let _ = uwm::AppendMenuW(menu, flags(cfg.pause_in_game), M_PAUSE, PCWSTR::from_raw(wide("游戏中停止监控").as_ptr()));
    let _ = uwm::AppendMenuW(menu, flags(cfg.desktop_only), M_DESKTOP_ONLY, PCWSTR::from_raw(wide("桌面常驻模式").as_ptr()));
    let _ = uwm::AppendMenuW(menu, flags(cfg.click_through), M_CLICK_THROUGH, PCWSTR::from_raw(wide("鼠标可穿透").as_ptr()));
    let _ = uwm::AppendMenuW(menu, uwm::MF_SEPARATOR, 0, PCWSTR::null());
    // v1.8.0 对齐：目标显卡子菜单删除（单卡机器无选择意义，固定显存最大的卡）
    // 位置子菜单
    let Ok(pos_menu) = uwm::CreatePopupMenu() else { let _ = uwm::DestroyMenu(menu); return };
    for i in 0..8 {
        let _ = uwm::AppendMenuW(pos_menu, flags(cfg.position == POS_KEYS[i]), M_POS + i, PCWSTR::from_raw(wide(POS_LABELS[i]).as_ptr()));
    }
    let _ = uwm::AppendMenuW(menu, uwm::MF_POPUP, pos_menu.0 as usize, PCWSTR::from_raw(wide("显示位置").as_ptr()));
    let _ = uwm::AppendMenuW(menu, uwm::MF_SEPARATOR, 0, PCWSTR::null());
    let _ = uwm::AppendMenuW(menu, uwm::MF_STRING, M_DIAG, PCWSTR::from_raw(wide("诊断写日志").as_ptr()));
    let _ = uwm::AppendMenuW(menu, uwm::MF_STRING, M_OPEN_CFG, PCWSTR::from_raw(wide("打开 config.json").as_ptr()));
    let _ = uwm::AppendMenuW(menu, uwm::MF_STRING, M_RESET, PCWSTR::from_raw(wide("恢复默认").as_ptr()));
    let _ = uwm::AppendMenuW(menu, uwm::MF_STRING, M_CLOSE, PCWSTR::from_raw(wide("关闭悬浮窗").as_ptr()));
    let _ = uwm::SetForegroundWindow(hwnd);
    let _ = uwm::TrackPopupMenu(menu, uwm::TPM_RIGHTBUTTON, x, y, Some(0), hwnd, None);
    let _ = uwm::DestroyMenu(menu);
}

unsafe fn handle_command(state: &Arc<HudState>, id: usize) {
    let cfg = state.effective();
    if let Some(i) = M_SHOW.iter().position(|m| *m == id) {
        let key = M_SHOW_KEYS[i];
        let cur = [cfg.show_cpu, cfg.show_gpu, cfg.show_vram, cfg.show_ram, cfg.show_cpu_freq, cfg.show_gpu_freq][i];
        state.set_pref(key, serde_json::Value::Bool(!cur));
        return;
    }
    match id {
        M_PAUSE => state.set_pref("pause_in_game", serde_json::Value::Bool(!cfg.pause_in_game)),
        M_DESKTOP_ONLY => state.set_pref("desktop_only", serde_json::Value::Bool(!cfg.desktop_only)),
        M_CLICK_THROUGH => state.set_pref("click_through", serde_json::Value::Bool(!cfg.click_through)),
        M_DIAG => {
            let diag = lock_or(&state.gpu).diagnostics();
            let m = lock_or(&state.metrics).clone();
            state.log(&format!("HUD 诊断: cpu={:.1} ram={:.1} gpu={:?} vram={:?} {}", m.cpu, m.ram, m.gpu, m.vram, diag));
        }
        M_OPEN_CFG => {
            let _ = std::process::Command::new("notepad").arg(state.app_dir.join("config.json")).spawn();
        }
        M_RESET => state.reset_prefs(),
        M_CLOSE => state.set_pref("hidden", serde_json::Value::Bool(true)),
        _ => {
            if id >= M_POS && id < M_POS + 8 {
                state.set_pref("position", serde_json::json!(POS_KEYS[id - M_POS]));
            }
        }
    }
}

unsafe extern "system" fn hud_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    HUD.with(|cell| {
        let state = match cell.borrow().as_ref() {
            Some(s) => s.clone(),
            None => return uwm::DefWindowProcW(hwnd, msg, wparam, lparam),
        };
        match msg {
            uwm::WM_ERASEBKGND => {
                // 返回 TRUE 阻止系统用默认白刷擦背景（我们在 WM_PAINT 里自己画深色 BG）
                LRESULT(1)
            }
            uwm::WM_PAINT => {
                draw(hwnd, &state);
                LRESULT(0)
            }
            uwm::WM_TIMER => {
                // 窗口线程只触发采样线程重绘；重绘经 InvalidateRect 触发 WM_PAINT
                state.sample();
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            uwm::WM_NCHITTEST => {
                // 整窗可拖（生产 HTCAPTION）；穿透时交给系统
                if state.effective().click_through {
                    uwm::DefWindowProcW(hwnd, msg, wparam, lparam)
                } else {
                    LRESULT(uwm::HTCAPTION as isize)
                }
            }
            uwm::WM_EXITSIZEMOVE => {
                // 拖拽结束：单次写入 position="custom" + (x, y) 到 data/hud.json，避免 3 次写 config.json
                let mut r = RECT::default();
                if uwm::GetWindowRect(hwnd, &mut r).is_ok() {
                    state.set_custom_pos(r.left, r.top);
                }
                LRESULT(0)
            }
            uwm::WM_NCRBUTTONUP => {
                // 整窗 WM_NCHITTEST=HTCAPTION，右键落在非客户区：不走 WM_CONTEXTMENU，
                // DefWindowProc 只会去找系统菜单（本窗口没有）→ 菜单永不弹出。
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                show_menu(hwnd, &state, x, y);
                LRESULT(0)
            }
            uwm::WM_CONTEXTMENU => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let (x, y) = if x == -1 && y == -1 {
                    let mut r = RECT::default();
                    let _ = uwm::GetWindowRect(hwnd, &mut r);
                    (r.left + 20, r.top + 20)
                } else {
                    (x, y)
                };
                show_menu(hwnd, &state, x, y);
                LRESULT(0)
            }
            uwm::WM_COMMAND => {
                handle_command(&state, wparam.0 & 0xFFFF);
                LRESULT(0)
            }
            uwm::WM_CLOSE => {
                let _ = uwm::DestroyWindow(hwnd);
                LRESULT(0)
            }
            uwm::WM_DESTROY => {
                *lock_or(&state.hwnd) = None;
                state.signal_stop();
                uwm::PostQuitMessage(0);
                LRESULT(0)
            }
            _ => uwm::DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    })
}

struct StartingReset(Arc<HudState>);
impl Drop for StartingReset {
    fn drop(&mut self) {
        self.0.starting.store(false, Ordering::SeqCst);
        HUD.with(|cell| *cell.borrow_mut() = None);
        {
            *lock_or(&self.0.watcher_alive.0) = false;
        }
        self.0.watcher_alive.1.notify_all();
    }
}

fn watcher_main(state: Arc<HudState>) {
    let _reset = StartingReset(Arc::clone(&state));
    HUD.with(|cell| *cell.borrow_mut() = Some(state.clone()));
    unsafe {
        // v0.6.2：HUD 线程单独声明 per-monitor DPI aware。
        // 守护进程本身不感知 DPI（GetProcessDpiAwareness=0），96dpi 光栅的文字
        // 被 DWM 按 1.5 倍位图拉伸，就是"面板文字糊"的根因；这里只影响本线程，
        // 不动其它插件的窗口。
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0);
        let Ok(hinst) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
            state.log("GetModuleHandleW 失败，HUD 线程退出");
            return;
        };
        let mut wc = uwm::WNDCLASSW::default();
        wc.lpfnWndProc = Some(hud_wndproc);
        wc.hInstance = hinst.into();
        // 类名带单调序号：旧模块的类名仍会被占用，失败时递增重试，
        // 不能假定新模块永远从 _1 开始。
        let (cls_name, cls_w) = {
            let mut chosen = None;
            for _ in 0..4096 {
                let seq = CLASS_SEQ.fetch_add(1, Ordering::SeqCst);
                let name = format!("WBOX_rs_desktop_hud_{}_{}", std::process::id(), seq);
                let w = wide(&name);
                wc.lpszClassName = PCWSTR::from_raw(w.as_ptr());
                if uwm::RegisterClassW(&wc) != 0 {
                    chosen = Some((name, w));
                    break;
                }
            }
            match chosen {
                Some(v) => v,
                None => {
                    state.log("RegisterClassW 连续重试仍失败，HUD 线程退出");
                    return;
                }
            }
        };
        let cfg = state.effective();
        // 桌面常驻时优先在创建阶段直接挂到 WorkerW 并带 WS_CHILD：事后 SetParent
        // 的分层子窗在这里会丢失 LWA_ALPHA（背景变成不透明纯色）；直接创建的子窗
        // 才能保留半透明。该路径建窗失败时，下面回退顶层 + HWND_BOTTOM。
        let layer_parent = if cfg.desktop_only { find_desktop_workerw() } else { None };
        state.log(&format!(
            "HUD 创建模式: desktop_only={} workerw_found={} parent={:?} cls={}",
            cfg.desktop_only,
            layer_parent.is_some(),
            layer_parent,
            cls_name
        ));
        let mut ex = uwm::WS_EX_LAYERED | uwm::WS_EX_TOOLWINDOW;
        if layer_parent.is_none() {
            ex |= uwm::WS_EX_TOPMOST;
        }
        if cfg.click_through {
            ex |= uwm::WS_EX_TRANSPARENT; // 鼠标穿透
        }
        let (pad, line_h, fpx, _scale) = hud_metrics(&cfg, HWND(std::ptr::null_mut()));
        let _ = (pad, line_h);
        let title_w = wide("WBOX-rs HUD");
        let child_mode = layer_parent.is_some();
        let create = |ex: uwm::WINDOW_EX_STYLE, style: uwm::WINDOW_STYLE, parent: Option<HWND>| {
            uwm::CreateWindowExW(
                ex,
                PCWSTR::from_raw(cls_w.as_ptr()),
                PCWSTR::from_raw(title_w.as_ptr()),
                style,
                0,
                0,
                160,
                line_h + 24,
                parent,
                None,
                Some(hinst.into()),
                None,
            )
        };
        let (hwnd, ex_used) = match create(
            ex,
            if child_mode { uwm::WS_CHILD } else { uwm::WS_POPUP },
            layer_parent,
        ) {
            Ok(h) => (h, ex),
            Err(e) => {
                state.log(&format!(
                    "HUD CreateWindowExW 子窗失败: {:?} child={} parent={:?}",
                    e, child_mode, layer_parent
                ));
                if !child_mode {
                    return;
                }
                // 桌面常驻回退：顶层但不要置顶，place() 会沉到 Z 序底部；
                // 顶层 LWA_ALPHA 能生效，优先保证半透明。
                let ex2 = ex;
                match create(ex2, uwm::WS_POPUP, None) {
                    Ok(h) => {
                        state.log("HUD 子窗创建失败，已回退顶层 + HWND_BOTTOM（顶层分层保持半透明）");
                        (h, ex2)
                    }
                    Err(e2) => {
                        state.log(&format!("HUD 顶层回退仍失败: {:?}（线程退出）", e2));
                        return;
                    }
                }
            }
        };
        if !state.effective().enabled || state.stopping.load(Ordering::SeqCst) {
            let _ = uwm::DestroyWindow(hwnd);
            let _ = uwm::UnregisterClassW(PCWSTR::from_raw(cls_w.as_ptr()), Some(hinst.into()));
            return;
        }
        *lock_or(&state.hwnd) = Some(hwnd.0 as isize);
        // 等宽字体（对齐生产 Consolas），按 DPI 定字号并缓存到 state
        *lock_or(&state.font) = make_font(fpx);
        *lock_or(&state.font_px) = fpx;
        // 整窗半透明（对齐生产 opacity，默认 215）
        let alpha = cfg.opacity.clamp(40, 255) as u8;
        let la_res = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, windows::Win32::UI::WindowsAndMessaging::LWA_ALPHA);
        state.log(&format!("HUD layered: alpha={} res={:?} ex={:#x} dpi={} font={}px", alpha, la_res, ex_used.0, hud_dpi(hwnd), fpx));
        // 建窗口后先采样一次并定位
        state.sample();
        state.place(hwnd);
        if state.user_hidden.load(Ordering::SeqCst) || state.hidden.load(Ordering::SeqCst) {
            let _ = uwm::ShowWindow(hwnd, uwm::SW_HIDE);
        } else {
            let _ = uwm::ShowWindow(hwnd, uwm::SW_SHOW);
        }
        lock_or(&state.gpu).set_select("auto"); // v1.8.0：目标显卡选择已删，固定显存最大
        state.starting.store(false, Ordering::SeqCst);
        let ms = cfg.refresh_ms.clamp(200, 5000) as u32;
        // 采样/重绘：独立采样线程（对齐生产 v1.6.0 三段模型）。
        // 窗口线程只处理消息与绘制；采样线程按 refresh_ms 自转，PostMessage 通知重绘。
        let sampler_jh = {
            let st = Arc::clone(&state);
            let hraw = hwnd.0 as isize;
            std::thread::spawn(move || sampler_thread(st, hraw))
        };
        state.log(&format!(
            "桌面监控悬浮窗已启动（{}ms 刷新，穿透={}，位置={}，采样线程独立）",
            ms, cfg.click_through, cfg.position
        ));

        let mut msg = uwm::MSG::default();
        loop {
            let r = uwm::GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            if msg.message == WM_APP_REFRESH {
                state.apply_window_refresh(hwnd);
                continue;
            }
            if msg.message == WM_APP_SAMPLE {
                // 采样文本变长（如内存从 9.xG 升到 12.xG）或行数/DPI 变化时先扩容重定位再重绘
                let cfg = state.effective();
                let (need_w, need_h) = state.desired_size(hwnd, &cfg);
                let mut cr = RECT::default();
                let (cur_w, cur_h) = if uwm::GetClientRect(hwnd, &mut cr).is_ok() {
                    (cr.right - cr.left, cr.bottom - cr.top)
                } else {
                    (0, 0)
                };
                if should_relayout(cur_w, cur_h, need_w, need_h) {
                    state.place(hwnd);
                }
                // 采样线程已完成这一拍，窗口线程只负责重绘
                let _ = InvalidateRect(Some(hwnd), None, false);
                continue;
            }
            let _ = uwm::TranslateMessage(&msg);
            uwm::DispatchMessageW(&msg);
        }
        // 消息循环退出：唤醒并等待采样线程退出，释放 GDI 字体/画刷/窗口类及 ADL/PDH 上下文
        state.signal_stop();
        let _ = sampler_jh.join();
        *lock_or(&state.hwnd) = None;
        *lock_or(&state.adl) = None;
        *lock_or(&state.perf) = None;
        if let Some(f) = lock_or(&state.font).take() {
            let _ = DeleteObject(HGDIOBJ(f as *mut core::ffi::c_void));
        }
        if let Some(b) = lock_or(&state.bg_brush).take() {
            let _ = DeleteObject(HGDIOBJ(b as *mut core::ffi::c_void));
        }
        let _ = uwm::UnregisterClassW(PCWSTR::from_raw(cls_w.as_ptr()), Some(hinst.into()));
    }
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(DesktopHudPlugin {
        cfg: DesktopHudConf::default(),
        state: None,
        session_pause: SessionPause::default(),
        exit_grace_sec: 180,
        app_dir: None,
    })
}

/// 采样线程（对齐生产 v1.6.0 三段模型的「采样线程」）：
/// 只做 PDH/ADL/DXGI 采样并 PostMessage 通知，绝不触碰窗口与消息循环。
/// stop_wake Condvar 支持退出/热重载时毫秒级唤醒退出；游戏期 pause_in_game 时跳过采样。
fn sampler_thread(state: Arc<HudState>, hwnd_raw: isize) {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    loop {
        let ms = state.effective().refresh_ms.clamp(200, 5000) as u64;
        {
            let mut stopped = lock_or(&state.stop_wake.0);
            if !*stopped && !state.stopping.load(Ordering::SeqCst) {
                let (guard, _) = state
                    .stop_wake
                    .1
                    .wait_timeout(stopped, Duration::from_millis(ms))
                    .unwrap_or_else(|e| e.into_inner());
                stopped = guard;
            }
            if *stopped || state.stopping.load(Ordering::SeqCst) {
                break;
            }
        }
        let c = state.effective();
        if !c.enabled || (c.pause_in_game && state.in_game.load(Ordering::SeqCst)) {
            continue;
        }
        state.sample();
        unsafe {
            let _ = uwm::PostMessageW(Some(hwnd), WM_APP_SAMPLE, WPARAM(0), LPARAM(0));
        }
    }
}

/// 会话暂停状态机：生产 desktop_hud 用 `session_state != 'idle'` 决定暂停，
/// 所以 active 和 grace 两个阶段都应停采样/隐藏。Rust 的 TickEnv 只暴露
/// session_active（active only），这里用 End 时的 exit_grace_sec 计时器复现
/// grace：进程表为空时按 host 的 retry_close 口径每 2s 顺延。
#[derive(Default)]
struct SessionPause {
    paused: bool,
    grace_until: Option<Instant>,
}

impl SessionPause {
    fn start(&mut self) {
        self.paused = true;
        self.grace_until = None;
    }

    fn end(&mut self, now: Instant, exit_grace_sec: u64) {
        self.paused = true;
        self.grace_until = Some(now + Duration::from_secs(exit_grace_sec.max(1)));
    }

    /// 每轮 tick 同步：active=true 一定暂停；active=false 时按 grace 计时器保持暂停，
    /// 过期且进程表为空则顺延 2s（对齐 main.rs 的 retry_close 语义）。
    fn sync(&mut self, active: bool, now: Instant, snapshot_empty: bool) -> bool {
        if active {
            self.paused = true;
            self.grace_until = None;
        } else if let Some(until) = self.grace_until {
            if now < until {
                self.paused = true;
            } else if snapshot_empty {
                self.grace_until = Some(now + Duration::from_secs(2));
                self.paused = true;
            } else {
                self.grace_until = None;
                self.paused = false;
            }
        } else {
            self.paused = false;
        }
        self.paused
    }
}

pub struct DesktopHudPlugin {
    cfg: DesktopHudConf,
    state: Option<Arc<HudState>>,
    session_pause: SessionPause,
    exit_grace_sec: u64,
    /// 安装目录（config.json 所在）；ensure_state 时记录，on_config 时刷新 panel_keys
    app_dir: Option<std::path::PathBuf>,
}

impl DesktopHudPlugin {
    fn ensure_state(&mut self, env: &TickEnv) -> &Arc<HudState> {
        if self.state.is_none() {
            let data_dir = env.app_dir.join("data");
            let (prefs, user_hidden) = load_hud_prefs(&data_dir);
            self.app_dir = Some(env.app_dir.to_path_buf());
            let panel_keys = panel_keys_from_config(env.app_dir);
            self.state = Some(Arc::new(HudState {
                cfg: Mutex::new(self.cfg.clone()),
                prefs: Mutex::new(prefs),
                panel_keys: Mutex::new(panel_keys),
                effective_cfg: Mutex::new(None),
                dirty: AtomicBool::new(false),
                user_hidden: AtomicBool::new(user_hidden),
                app_dir: env.app_dir.to_path_buf(),
                data_dir,
                in_game: AtomicBool::new(false),
                hidden: AtomicBool::new(false),
                starting: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                stop_wake: (Mutex::new(false), Condvar::new()),
                watcher_alive: (Mutex::new(false), Condvar::new()),
                cpu_prev: Mutex::new((0, 0, 0)),
                metrics: Mutex::new(Metrics::default()),
                hwnd: Mutex::new(None),
                font: Mutex::new(None),
                font_px: Mutex::new(0),
                bg_brush: Mutex::new(None),
                gpu: Mutex::new(wbox_core::gpu::GpuSampler::new()),
                cpu_base: Mutex::new(None),
                perf: Mutex::new(None),
                gpu_freq_cache: Mutex::new((None, None)),
                adl: Mutex::new(None),
                adl_try: Mutex::new(None),
                log: env.log.clone(),
            }));
        }
        self.state.as_ref().unwrap()
    }

    /// 会话开始/结束：隐藏或恢复（pause_in_game 语义：会话中连采样一起停）
    fn apply_game_state(state: &Arc<HudState>) {
        let cfg = state.effective();
        let raw = state.in_game.load(Ordering::SeqCst);
        // v1.8.0 对齐：hide_in_game 已删（被 pause_in_game 遮蔽），会话中一律由 pause_in_game 决定停采样+隐藏
        let in_game = raw && cfg.pause_in_game;
        let was_hidden = state.hidden.swap(in_game, Ordering::SeqCst);
        if was_hidden != in_game {
            if in_game {
                if cfg.pause_in_game {
                    state.log("桌面监控暂停采样（游戏会话）");
                } else {
                    state.log("桌面监控隐藏（游戏会话，采样继续）");
                }
            } else {
                state.log("桌面监控恢复采样（游戏会话结束）");
            }
            state.refresh_window();
        }
    }
}

impl Plugin for DesktopHudPlugin {
    fn id(&self) -> &'static str {
        "desktop_hud"
    }
    fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn on_config(&mut self, cfg: &Config) {
        let was_enabled = self.cfg.enabled;
        self.cfg = cfg.desktop_hud.clone();
        self.exit_grace_sec = cfg.exit_grace_sec.max(1);
        // v1.7.4 对齐：config 变了就重读面板写过的键集合（生产 _cfg_mtime/_panel_keys）
        if let Some(dir) = &self.app_dir {
            let keys = panel_keys_from_config(dir);
            if let Some(s) = self.state.as_ref() {
                *lock_or(&s.panel_keys) = keys;
                s.invalidate_effective();
            }
        }
        if let Some(s) = self.state.as_ref() {
            *lock_or(&s.cfg) = cfg.desktop_hud.clone();
            s.invalidate_effective();
            // R10/P-B2：热禁用 desktop_hud 时落盘偏好并优雅关闭 HUD 窗口（自动结束窗口线程与采样线程、释放句柄）
            if !cfg.desktop_hud.enabled {
                s.signal_stop();
                s.persist();
                let hwnd = lock_or(&s.hwnd).take();
                if let Some(h) = hwnd {
                    unsafe {
                        let _ = uwm::PostMessageW(
                            Some(HWND(h as *mut core::ffi::c_void)),
                            uwm::WM_CLOSE,
                            windows::Win32::Foundation::WPARAM(0),
                            windows::Win32::Foundation::LPARAM(0),
                        );
                    }
                    s.log("桌面监控已热禁用，已关闭悬浮窗与采样线程");
                }
                return;
            }
            // DEF-003：热重载时 `was_enabled` 可能已经是 true（同一次重载里
            // 状态不同步/多轮 on_config）。以 data/hud.json 里持久化的 hidden
            // 为准：enabled 且 hidden=true 就清掉并立刻刷新窗口；同时保留
            // disabled→enabled 的兼容判断（hidden 可能还没 flush）。
            let hidden_on_disk = self
                .app_dir
                .as_ref()
                .map(|d| load_hud_prefs(&d.join("data")).1)
                .unwrap_or(false);
            let reenabled = cfg.desktop_hud.enabled && (hidden_on_disk || !was_enabled);
            if reenabled && s.user_hidden.load(Ordering::SeqCst) {
                s.user_hidden.store(false, Ordering::SeqCst);
                s.dirty.store(true, Ordering::SeqCst);
            }
            s.refresh_window();
        }
    }

    fn on_session(&mut self, ev: SessionEvent, env: &mut TickEnv) {
        let Some(s) = self.state.as_ref() else { return };
        match ev {
            SessionEvent::Start => {
                self.session_pause.start();
                s.in_game.store(true, Ordering::SeqCst);
                Self::apply_game_state(s);
            }
            SessionEvent::Resume => {
                // 宽限期内闪断重进：游戏态不变，按当前状态同步可见性
                self.session_pause.start();
                s.in_game.store(true, Ordering::SeqCst);
                Self::apply_game_state(s);
            }
            SessionEvent::End => {
                // End 发生在 active→grace；生产此时 session_state 仍是 grace，
                // pause_in_game 继续暂停，直到 grace 真正过期/进程表可确认。
                self.session_pause.end(env.now, self.exit_grace_sec);
                s.in_game.store(true, Ordering::SeqCst);
                Self::apply_game_state(s);
            }
        }
    }

    /// 守护退出（对齐生产 on_exit）：先排空偏好落盘，再唤醒采样与窗口线程并在 1.5s 内同步回收（满足 <=2s 契约）。
    fn on_exit(&mut self, _reason: &str, _log: &dyn Fn(&str)) {
        if let Some(s) = self.state.as_ref() {
            s.signal_stop();
            s.persist();
            let hwnd = lock_or(&s.hwnd).take().map(|h| HWND(h as *mut core::ffi::c_void));
            if let Some(h) = hwnd {
                unsafe {
                    let _ = uwm::PostMessageW(
                        Some(h),
                        uwm::WM_CLOSE,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            }
            let _ = s.wait_watcher_exit(Duration::from_millis(1500));
        }
        self.state = None;
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        let state = self.ensure_state(env).clone();
        // 菜单/拖拽偏好批量落盘（生产 on_tick 持久化语义）
        state.persist();
        // 每轮同步 active/grace：同时兜底 on_session 漏发（闪断等）与
        // pause_in_game 在会话中被热切换后的显隐刷新（生产 _sync_visible 每 tick 同义）。
        let paused = self.session_pause.sync(
            env.session_active,
            env.now,
            env.snapshot.entries.is_empty(),
        );
        state.in_game.store(paused, Ordering::SeqCst);
        Self::apply_game_state(&state);
        // 首次 tick 拉起窗口线程（starting + watcher_alive + hwnd 三重防重）
        let hwnd_alive = lock_or(&state.hwnd).is_some();
        let watcher_busy = *lock_or(&state.watcher_alive.0);
        if !hwnd_alive && !watcher_busy && self.cfg.enabled && !state.starting.swap(true, Ordering::SeqCst) {
            state.reset_stop();
            *lock_or(&state.watcher_alive.0) = true;
            std::thread::spawn(move || watcher_main(state));
        }
    }
}#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_thresholds() {
        // warn=70 high=90：90 以上红，70-89 琥珀，低于白
        let red = color_for(90.0, 70, 90);
        let amber = color_for(75.0, 70, 90);
        let normal = color_for(30.0, 70, 90);
        assert_ne!(red, amber);
        assert_ne!(amber, normal);
        assert_ne!(red, normal);
    }

    #[test]
    fn hud_defaults_align_production() {
        let c = DesktopHudConf::default();
        assert_eq!(c.position, "top-right");
        assert_eq!(c.refresh_ms, 1000);
        assert!(c.enabled); // 生产 desktop_hud_enabled 默认 True
        assert!(!c.show_cpu_freq);
        assert!(!c.show_gpu_freq);
    }

    #[test]
    fn merge_prefs_panel_keys_win_over_runtime_prefs() {
        // v1.7.4 对齐：面板写过的键（config 段真实存在）以 config 为准，
        // 悬浮窗菜单的历史选择（prefs）不再挡住面板设置
        let mut base = DesktopHudConf::default();
        base.position = "bottom-left".into(); // 面板刚改成左下
        let mut prefs = serde_json::Map::new();
        prefs.insert("position".into(), serde_json::json!("top-right")); // 菜单历史选择
        let mut panel_keys = std::collections::HashSet::new();
        panel_keys.insert("position".to_string());
        let merged = merge_prefs(base.clone(), &prefs, &panel_keys);
        assert_eq!(merged.position, "bottom-left", "面板写过的键必须赢过 prefs");
    }

    #[test]
    fn merge_prefs_runtime_prefs_win_when_panel_never_touched() {
        // 面板没动过的键：prefs（悬浮窗菜单/拖拽）照旧生效
        let base = DesktopHudConf::default();
        let mut prefs = serde_json::Map::new();
        prefs.insert("position".into(), serde_json::json!("top-center"));
        let merged = merge_prefs(base, &prefs, &std::collections::HashSet::new());
        assert_eq!(merged.position, "top-center");
    }

    #[test]
    fn merge_prefs_removed_keys_from_legacy_hud_json_are_dropped() {
        // v1.8.0 对齐：旧 hud.json 残留的已删除键不再进入合并结果
        let base = DesktopHudConf::default();
        let mut prefs = serde_json::Map::new();
        prefs.insert("gpu_select".into(), serde_json::json!("load"));
        prefs.insert("hide_in_game".into(), serde_json::json!(false));
        prefs.insert("pct_decimals".into(), serde_json::json!(1));
        let merged = merge_prefs(base, &prefs, &std::collections::HashSet::new());
        assert_eq!(merged.refresh_ms, 1000); // 基础值原样保留
    }

    #[test]
    fn session_pause_holds_through_grace_then_resumes() {
        let t0 = Instant::now();
        let mut sp = SessionPause::default();
        assert!(!sp.sync(false, t0, false));
        assert!(sp.sync(true, t0, false));
        sp.end(t0, 10);
        assert!(sp.sync(false, t0 + Duration::from_secs(5), false));
        assert!(!sp.sync(false, t0 + Duration::from_secs(11), false));
    }

    #[test]
    fn session_pause_extends_while_process_table_empty() {
        let t0 = Instant::now();
        let mut sp = SessionPause::default();
        sp.end(t0, 1);
        assert!(sp.sync(false, t0 + Duration::from_secs(2), true));
        assert!(sp.sync(false, t0 + Duration::from_secs(3), true));
        assert!(!sp.sync(false, t0 + Duration::from_secs(5), false));
    }

    #[test]
    fn session_pause_resume_clears_grace() {
        let t0 = Instant::now();
        let mut sp = SessionPause::default();
        sp.end(t0, 10);
        assert!(sp.sync(false, t0 + Duration::from_secs(5), false));
        sp.start();
        assert!(sp.sync(true, t0 + Duration::from_secs(6), false));
        assert!(sp.grace_until.is_none());
    }

    fn test_hud_state(
        dir: &std::path::Path,
        user_hidden: bool,
    ) -> std::sync::Arc<HudState> {
        use std::sync::atomic::AtomicBool;
        std::sync::Arc::new(HudState {
            cfg: Mutex::new(DesktopHudConf::default()),
            prefs: Mutex::new(serde_json::Map::new()),
            panel_keys: Mutex::new(std::collections::HashSet::new()),
            effective_cfg: Mutex::new(None),
            dirty: AtomicBool::new(false),
            user_hidden: AtomicBool::new(user_hidden),
            app_dir: dir.to_path_buf(),
            data_dir: dir.join("data"),
            in_game: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            starting: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            stop_wake: (Mutex::new(false), Condvar::new()),
            watcher_alive: (Mutex::new(false), Condvar::new()),
            cpu_prev: Mutex::new((0, 0, 0)),
            metrics: Mutex::new(Metrics::default()),
            hwnd: Mutex::new(None),
            font: Mutex::new(None),
            font_px: Mutex::new(0),
            bg_brush: Mutex::new(None),
            gpu: Mutex::new(wbox_core::gpu::GpuSampler::new()),
            cpu_base: Mutex::new(None),
            perf: Mutex::new(None),
            gpu_freq_cache: Mutex::new((None, None)),
            adl: Mutex::new(None),
            adl_try: Mutex::new(None),
            log: wbox_core::events::EventLog::new(dir),
        })
    }

    #[test]
    fn hot_reload_clears_hidden_from_hud_json() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-hidden-reload-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("data").join("hud.json"),
            r#"{"prefs":{},"hidden":true}"#,
        )
        .unwrap();
        let state = test_hud_state(&dir, true);
        let mut plugin_cfg = DesktopHudConf::default();
        plugin_cfg.enabled = true; // 模拟 was_enabled 已经为 true 的热重载
        let mut plugin = DesktopHudPlugin {
            cfg: plugin_cfg,
            state: Some(state.clone()),
            session_pause: SessionPause::default(),
            exit_grace_sec: 180,
            app_dir: Some(dir.clone()),
        };
        let mut cfg = Config::default();
        cfg.desktop_hud.enabled = true;
        plugin.on_config(&cfg);
        assert!(
            !state.user_hidden.load(Ordering::SeqCst),
            "hud.json hidden=true 热启用后必须清 hidden"
        );
        assert!(state.dirty.load(Ordering::SeqCst));
        state.persist();
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("data").join("hud.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(v["hidden"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_pref_overrides_panel_keys_and_writes_config_json() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-menu-override-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"desktop_hud_enabled":true,"desktop_hud":{"show_cpu":true,"position":"bottom-center","click_through":false}}"#,
        )
        .unwrap();
        let state = test_hud_state(&dir, false);
        *state.panel_keys.lock().unwrap() = panel_keys_from_config(&dir);
        state.cfg.lock().unwrap().position = "bottom-center".into();

        // 右键菜单点击「取消处理器占用」「切换位置到右上」「开启鼠标穿透」
        state.set_pref("show_cpu", serde_json::json!(false));
        state.set_pref("position", serde_json::json!("top-right"));
        state.set_pref("click_through", serde_json::json!(true));

        let eff = state.effective();
        assert!(!eff.show_cpu, "右键取消 show_cpu 必须立即生效，不得被 panel_keys 屏蔽");
        assert_eq!(eff.position, "top-right");
        assert!(eff.click_through);

        // 同步写回 config.json 验证
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(v["desktop_hud"]["show_cpu"], serde_json::json!(false));
        assert_eq!(v["desktop_hud"]["position"], serde_json::json!("top-right"));
        assert_eq!(v["desktop_hud"]["click_through"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_prefs_restores_defaults_even_when_panel_keys_populated() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-menu-reset-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"desktop_hud_enabled":true,"desktop_hud":{"show_cpu":false,"position":"bottom-left"}}"#,
        )
        .unwrap();
        let state = test_hud_state(&dir, false);
        {
            let mut c = state.cfg.lock().unwrap();
            c.show_cpu = false;
            c.position = "bottom-left".into();
        }
        *state.panel_keys.lock().unwrap() = panel_keys_from_config(&dir);
        state.reset_prefs();

        let eff = state.effective();
        assert!(eff.show_cpu);
        assert_eq!(eff.position, "top-right");
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(v["desktop_hud"]["show_cpu"], serde_json::json!(true));
        assert_eq!(v["desktop_hud"]["position"], serde_json::json!("top-right"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_close_disables_desktop_hud_in_config_json() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-menu-close-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"desktop_hud_enabled":true,"desktop_hud":{"show_cpu":true}}"#,
        )
        .unwrap();
        let state = test_hud_state(&dir, false);
        state.set_pref("hidden", serde_json::json!(true));
        assert!(state.user_hidden.load(Ordering::SeqCst));
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(v["desktop_hud_enabled"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sample_relayout_expands_on_wider_text_without_shrink_jitter() {
        // 9.x/32G (240px) -> 12.3/32G (252px)：必须扩容
        assert!(should_relayout(240, 144, 252, 144));
        // 宽高一致：不重复 SetWindowPos / 刷日志
        assert!(!should_relayout(252, 144, 252, 144));
        // 12.3/32G 回落到 9.8/32G：不回缩，避免居中/靠右位置左右抖动
        assert!(!should_relayout(252, 144, 240, 144));
        // 行数或 DPI 引起高度变化：同步调整
        assert!(should_relayout(252, 144, 252, 114));
    }

    #[test]
    fn adl_destroy_passes_handle_by_value() {
        use std::sync::atomic::AtomicUsize;
        static GOT_ARG: AtomicUsize = AtomicUsize::new(0);
        static CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn mock_destroy(ctx: *mut core::ffi::c_void) -> i32 {
            CALL_COUNT.fetch_add(1, Ordering::SeqCst);
            GOT_ARG.store(ctx as usize, Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn mock_pm(_: *mut core::ffi::c_void, _: i32, _: *mut AdlPmLog) -> i32 {
            -1
        }
        let fake_ctx = 0x1234_5678usize as *mut core::ffi::c_void;
        let clk = AdlClock {
            lib: windows::Win32::Foundation::HMODULE(core::ptr::null_mut()),
            ctx: fake_ctx,
            destroy: Some(mock_destroy),
            idx: 0,
            pm: mock_pm,
        };
        drop(clk);
        assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(GOT_ARG.load(Ordering::SeqCst), fake_ctx as usize);

        // ctx 为空时不调用 destroy
        let null_clk = AdlClock {
            lib: windows::Win32::Foundation::HMODULE(core::ptr::null_mut()),
            ctx: core::ptr::null_mut(),
            destroy: Some(mock_destroy),
            idx: 0,
            pm: mock_pm,
        };
        drop(null_clk);
        assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn adl_open_and_drop_twice_no_crash() {
        for round in 0..2 {
            if let Some(clk) = unsafe { AdlClock::open() } {
                let _ = unsafe { clk.mhz() };
                drop(clk);
                eprintln!("adl_open_and_drop_twice_no_crash round={} ok", round);
            }
        }
    }

    #[test]
    fn stop_wake_wakes_waiter_immediately() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-stop-wake-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let state = test_hud_state(&dir, false);
        let st2 = std::sync::Arc::clone(&state);
        let t0 = Instant::now();
        let jh = std::thread::spawn(move || {
            let guard = lock_or(&st2.stop_wake.0);
            if !*guard {
                let _ = st2.stop_wake.1.wait_timeout(guard, Duration::from_secs(5));
            }
        });
        std::thread::sleep(Duration::from_millis(30));
        state.signal_stop();
        jh.join().unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "stop_wake 应立即唤醒等待线程，实际 {:?}",
            t0.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
