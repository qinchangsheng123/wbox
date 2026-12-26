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
use wbox_core::host_api as wui;
use wbox_core::host_api::{
    Color, GdiObj, Hdc, HostAdlClock, HostApi, HostGpuSampler, HostHandle, HostSingleCounter,
    Hwnd, NullHost,
};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 采样线程 → 窗口线程的自定义消息（对齐生产 WM_APP_SAMPLE）：
/// 采样在线程里做，窗口线程只读快照重绘，驱动查询偶发变慢不再卡拖拽/菜单。
const WM_APP_SAMPLE: u32 = 0x8000 + 1;
const WM_APP_REFRESH: u32 = 0x8000 + 2;

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// 对齐生产 hud_overlay.py 的颜色常量（Color = 0x00BBGGRR）
const BG: Color = 0x0014_1418;  // RGB(24,20,20)
const FG: Color = 0x00E6_E6EB;  // RGB(235,230,230)
const DIM: Color = 0x009A_9AA0; // RGB(160,154,154)
const WARN: Color = 0x0050_A0F0; // 琥珀 RGB(240,160,80)
const HIGH: Color = 0x0050_50E6; // 红 RGB(230,80,80)

/// HUD 面板几何（对齐生产 hud_overlay._relayout）：
/// 内边距 = 8*scale、行高 = 字号*1.45、字号 = config.font_size*scale，
/// 宽度按实际文本量出来，不再是固定 240。
fn hud_dpi(host: &dyn HostApi, hwnd: Hwnd) -> u32 {
    host.dpi_for_window(hwnd)
}

/// 找壁纸层 WorkerW（生产 hud_overlay._find_desktop_workerw 同法）：
/// Progman 收到 0x052C 后会在图标层后生成空 WorkerW；找不到回退 Progman。
fn find_desktop_workerw(host: &dyn HostApi) -> Option<Hwnd> {
    host.find_desktop_workerw()
}

fn hud_metrics(host: &dyn HostApi, cfg: &DesktopHudConf, hwnd: Hwnd) -> (i32, i32, i32, f32) {
    let scale = (hud_dpi(host, hwnd) as f32 / 96.0).max(1.0);
    let font_px = ((cfg.font_size.max(9) as f32) * scale).round() as i32;
    let pad = (8.0 * scale).round().max(6.0) as i32;
    let line_h = (font_px as f32 * 1.45).round() as i32;
    (pad, line_h, font_px, scale)
}

/// 用已选好字体的现有 HDC 量一段文本像素宽（零 GetDC/ReleaseDC 开销）
fn measure_text_dc(host: &dyn HostApi, hdc: Hdc, text: &str) -> i32 {
    host.measure_text_dc(hdc, text)
}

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

fn screen_cpu(host: &dyn HostApi, prev_idle: &mut (u64, u64, u64)) -> f64 {
    host.screen_cpu(prev_idle)
}

fn ram_usage(host: &dyn HostApi) -> (f64, Option<u64>, Option<u64>) {
    host.ram_usage()
}

/// GPU 占用/显存（DXGI 显存 + PDH GPU 占用，AMD/N 卡通用，宿主经 HostApi GPU 回调实现）
/// 返回 (占用%, 显存%, 显存已用字节, 显存总量字节)
fn query_gpu(
    sampler: &mut dyn HostGpuSampler,
) -> (Option<f64>, Option<f64>, Option<u64>, Option<u64>) {
    sampler.sample()
}

fn color_for(pct: f64, warn: u32, high: u32) -> Color {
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
    /// 命名管道名（配置写入/读取均经守护 config_patch / config_get）
    pipe_name: String,
    host: HostHandle,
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
    gpu: Mutex<Box<dyn HostGpuSampler>>,
    cpu_base: Mutex<Option<f64>>,
    perf: Mutex<Option<Box<dyn HostSingleCounter>>>,
    gpu_freq_cache: Mutex<(Option<f64>, Option<Instant>)>,
    /// AMD ADL 句柄（懒打开；失败留 None，右列就显示 “-”，与生产降级一致）
    adl: Mutex<Option<Box<dyn HostAdlClock>>>,
    /// 上次尝试打开 ADL 的时刻（生产 RETRY_SEC=60 退避）
    adl_try: Mutex<Option<Instant>>,
    sample_count: AtomicU32,
    last_place_sig: Mutex<String>,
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

/// P0-5：经守护 config_get 读取 panel_keys（不再直接读 config.json）。
fn panel_keys_from_config_with(
    host: &dyn HostApi,
    pipe_name: &str,
) -> Result<std::collections::HashSet<String>, String> {
    let reply = host.daemon_config_get(pipe_name)?;
    let mut out = std::collections::HashSet::new();
    if let Some(seg) = reply
        .get("config")
        .and_then(|c| c.get("desktop_hud"))
        .and_then(|s| s.as_object())
    {
        out.extend(seg.keys().cloned());
    }
    Ok(out)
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

/// P0-5：经守护 config_patch 写入 desktop_hud 子段（以及可选顶层 desktop_hud_enabled）。
/// 守护按 config_schema 校验后原子落盘；守护未连接返回 Err，绝不回退直写 config.json。
fn patch_config_desktop_hud_with(
    host: &dyn HostApi,
    pipe_name: &str,
    hud_updates: &[(&str, serde_json::Value)],
    top_enabled: Option<bool>,
) -> Result<(), String> {
    let current = host.daemon_config_get(pipe_name).ok();
    let mut items: Vec<(Vec<String>, serde_json::Value)> = Vec::new();
    if let Some(en) = top_enabled {
        items.push((
            vec!["desktop_hud_enabled".to_string()],
            serde_json::Value::Bool(en),
        ));
        let nested_enabled = current
            .as_ref()
            .and_then(|r| r.get("config"))
            .and_then(|c| c.get("desktop_hud"))
            .and_then(|s| s.as_object())
            .map(|s| s.contains_key("enabled"))
            .unwrap_or(false);
        if nested_enabled {
            items.push((
                vec!["desktop_hud".to_string(), "enabled".to_string()],
                serde_json::Value::Bool(en),
            ));
        }
    }
    for (k, v) in hud_updates {
        items.push((
            vec!["desktop_hud".to_string(), (*k).to_string()],
            v.clone(),
        ));
    }
    if items.is_empty() {
        return Ok(());
    }
    host.daemon_config_patch(pipe_name, &items).map(|_| ())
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

    fn patch_cfg(&self, hud_updates: &[(&str, serde_json::Value)], top_enabled: Option<bool>) {
        if let Err(e) = patch_config_desktop_hud_with(
            self.host.as_ref(),
            &self.pipe_name,
            hud_updates,
            top_enabled,
        ) {
            self.log(&format!("配置写回失败（经守护 config_patch）: {}", e));
        }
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
                self.patch_cfg(&[], Some(false));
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
        self.patch_cfg(&[(key, value)], None);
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
        self.patch_cfg(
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
        self.patch_cfg(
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
        let _ = self.host.post_message(h, WM_APP_REFRESH, 0, 0);
    }

    /// 窗口线程内执行 prefs 变化后的样式、显隐、定位与重绘
    fn apply_window_refresh(&self, hwnd: Hwnd) {
        let host = self.host.as_ref();
        let cfg = self.effective();
        let mut ex = host.window_ex_style(hwnd);
        if cfg.click_through {
            ex |= wui::WS_EX_TRANSPARENT;
        } else {
            ex &= !wui::WS_EX_TRANSPARENT;
        }
        host.set_window_ex_style(hwnd, ex);
        let show = cfg.enabled
            && !self.user_hidden.load(Ordering::SeqCst)
            && !self.hidden.load(Ordering::SeqCst);
        host.show_window(hwnd, show);
        self.place(hwnd);
        host.invalidate_rect(hwnd);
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
        let _ = self
            .host
            .atomic_write_bytes(&self.data_dir.join("hud.json"), doc.to_string().as_bytes());
    }

    /// GPU 频率（生产 hud_metrics 顺序：有 N 卡先问 nvidia-smi，AMD 走 ADL PMLog）。
    /// 两条都不可用返回 None → 右列 “-”，与正式版降级表现一致。
    fn gpu_clock_mhz(&self) -> Option<f64> {
        if let Some(v) = self.host.nvidia_clock_mhz() {
            return Some(v);
        }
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
            *adl = self.host.adl_clock_open();
            if adl.is_none() {
                self.log("ADL 打不开（atiadlxx.dll 或 PMLog 不可用）：GPU 频率列显示 “-”");
                return None;
            }
        }
        adl.as_ref().and_then(|a| a.mhz())
    }

    fn sample(&self) {
        let host = self.host.as_ref();
        // 全程在局部变量完成 PDH/DXGI/ADL/nvidia-smi 采样，避免持 metrics 锁阻塞 UI WM_PAINT
        let cfg = self.effective();
        let cpu = {
            let mut prev = lock_or(&self.cpu_prev);
            screen_cpu(host, &mut prev)
        };
        let (ram, ram_used, ram_total) = ram_usage(host);
        let (gpu, vram, vram_used, vram_total) = {
            let mut sampler = lock_or(&self.gpu);
            query_gpu(&mut **sampler)
        };
        let mut cpu_freq = None;
        if cfg.show_cpu_freq {
            // 生产 hud_metrics：注册表 ~MHz × PDH % Processor Performance
            let base_opt = {
                let mut base = lock_or(&self.cpu_base);
                if base.is_none() {
                    *base = host.nominal_cpu_mhz();
                }
                *base
            };
            if let Some(b) = base_opt {
                let mut perf = lock_or(&self.perf);
                if perf.is_none() {
                    *perf = host
                        .single_counter(r"\Processor Information(_Total)\% Processor Performance");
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
        if self.sample_count.fetch_add(1, Ordering::Relaxed) == 2 {
            let diag = lock_or(&self.gpu).diagnostics();
            self.log(&format!("GPU 采样诊断: gpu={:?} vram={:?} {}", gpu, vram, diag));
        }
    }

    fn ensure_font(&self, fpx: i32) {
        let mut cur = lock_or(&self.font_px);
        if *cur != fpx {
            if let Some(old) = lock_or(&self.font).take() {
                self.host.delete_object(old);
            }
            *lock_or(&self.font) = self.host.make_font(fpx);
            *cur = fpx;
        }
    }

    fn desired_size(&self, hwnd: Hwnd, cfg: &DesktopHudConf) -> (i32, i32) {
        let host = self.host.as_ref();
        let (pad, line_h, fpx, _scale) = hud_metrics(host, cfg, hwnd);
        self.ensure_font(fpx);
        let font = *lock_or(&self.font);
        let lines = self.build_lines(cfg);
        let cells = hud_cells(host, hwnd, font, &lines, pad);
        let w = (cells.total + pad * 2).max(80);
        let h = line_h * cells.rows as i32 + pad * 2;
        (w, h)
    }

    /// 按配置把窗口放到目标位置（八位置 + 拖拽 custom）
    /// v0.6.2：HUD 线程改成 per-monitor DPI aware（SetThreadDpiAwarenessContext），
    /// GDI 文字直接按 144dpi 光栅，不再被 DWM 按 1.5 倍位图拉伸（这是"糊"的根因）；
    /// 坐标系随之统一成物理像素，GetMonitorInfoW / SetWindowPos 不再需要折算。
    fn place(&self, hwnd: Hwnd) {
        let host = self.host.as_ref();
        let cfg = self.effective();
        // v0.7.6：先自证线程 DPI 上下文（per-monitor aware），再计算工作区与尺寸。
        let prev_ctx = host.set_thread_dpi_awareness();
        let (sm_w, sm_h) = host.screen_size();
        let (pad, line_h, fpx, scale) = hud_metrics(host, &cfg, hwnd);
        self.ensure_font(fpx);
        let font = *lock_or(&self.font);
        let cells = hud_cells(host, hwnd, font, &self.build_lines(&cfg), pad);
        let w = (cells.total + pad * 2).max(80);
        let h = line_h * cells.rows as i32 + pad * 2;
        let work = monitor_work_area(host, hwnd);
        let margin = ((cfg.margin.max(0) as f32) * scale).round() as i32;
        let ax = work.left;
        let ay = work.top;
        let vw = work.right - work.left;
        let vh = work.bottom - work.top;
        let dpi = hud_dpi(host, hwnd);
        let (mut x, mut y) = if cfg.position == "custom" {
            let p = lock_or(&self.prefs);
            let px = p.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let py = p.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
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
        let style_bits = host.window_style(hwnd);
        let is_child = (style_bits & wui::WS_CHILD) != 0;
        if cfg.desktop_only {
            if is_child {
                if let Some(parent) = find_desktop_workerw(host) {
                    if host.get_parent(hwnd) != Some(parent) {
                        host.set_parent(hwnd, Some(parent));
                    }
                    if let Some(pr) = host.window_rect(parent) {
                        x -= pr.left;
                        y -= pr.top;
                    }
                    let _ = host.set_window_pos(
                        hwnd,
                        None,
                        x,
                        y,
                        w,
                        h,
                        wui::SWP_NOACTIVATE,
                    );
                } else {
                    let _ = host.set_window_pos(
                        hwnd,
                        Some(wui::INSERT_BOTTOM),
                        x,
                        y,
                        w,
                        h,
                        wui::SWP_NOACTIVATE,
                    );
                }
            } else {
                if let Some(cur) = host.get_parent(hwnd) {
                    let _ = cur;
                    host.set_parent(hwnd, None);
                }
                let ex_bits = host.window_ex_style(hwnd);
                if (ex_bits & wui::WS_EX_TOPMOST) != 0 {
                    host.set_window_ex_style(hwnd, ex_bits & !wui::WS_EX_TOPMOST);
                }
                let _ = host.set_window_pos(
                    hwnd,
                    Some(wui::INSERT_BOTTOM),
                    x,
                    y,
                    w,
                    h,
                    wui::SWP_NOACTIVATE | wui::SWP_FRAMECHANGED,
                );
            }
        } else {
            if is_child {
                let new_style = (style_bits & !wui::WS_CHILD) | wui::WS_POPUP;
                host.set_window_style(hwnd, new_style);
            }
            if let Some(cur) = host.get_parent(hwnd) {
                let _ = cur;
                host.set_parent(hwnd, None);
            }
            let _ = host.set_window_pos(
                hwnd,
                Some(wui::INSERT_TOPMOST),
                x,
                y,
                w,
                h,
                wui::SWP_NOACTIVATE | wui::SWP_FRAMECHANGED,
            );
        }
        let alpha = cfg.opacity.clamp(40, 255) as u8;
        let _ = host.set_layered_window_alpha(hwnd, alpha);
        if let Some(got) = host.window_rect(hwnd) {
            let got_w = got.right - got.left;
            let got_h = got.bottom - got.top;
            let sig = format!(
                "{}x{}@{}x{}:{}:{}:{}:{}",
                w, h, got_w, got_h, got.left, got.top, dpi, cfg.position
            );
            let mut prev_sig = lock_or(&self.last_place_sig);
            if *prev_sig != sig {
                *prev_sig = sig;
                self.log(&format!(
                    "HUD 实测定位: screen={}x{} prev_ctx={:#x} work={}x{} dpi={} scale={:.2} pos={} req={}x{}@{},{} -> got={}x{}@{},{}",
                    sm_w, sm_h, prev_ctx, vw, vh, dpi, scale, cfg.position, w, h, x, y, got_w, got_h, got.left, got.top
                ));
            }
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
    host: &dyn HostApi,
    hdc: Hdc,
    lines: &[(&'static str, String, Option<String>, Option<f64>)],
    pad: i32,
) -> HudCells {
    let label_w = measure_text_dc(host, hdc, "VRAM ").max(pad);
    let gap = measure_text_dc(host, hdc, "  ");
    let mut pct_w = 0;
    let mut extra_w = 0;
    for (_, pct, extra, _) in lines {
        pct_w = pct_w.max(measure_text_dc(host, hdc, pct));
        if let Some(e) = extra {
            extra_w = extra_w.max(measure_text_dc(host, hdc, e));
        }
    }
    let total = label_w + pct_w + gap + extra_w;
    HudCells { label_w, pct_w, gap, extra_w, total, rows: lines.len() }
}

fn hud_cells(
    host: &dyn HostApi,
    hwnd: Hwnd,
    font: Option<GdiObj>,
    lines: &[(&'static str, String, Option<String>, Option<f64>)],
    pad: i32,
) -> HudCells {
    let Some(hdc) = host.get_dc(hwnd) else {
        return HudCells { label_w: pad, pct_w: 0, gap: 0, extra_w: 0, total: pad, rows: lines.len() };
    };
    let mut old = None;
    if let Some(f) = font {
        old = Some(host.select_object(hdc, f));
    }
    let cells = hud_cells_dc(host, hdc, lines, pad);
    if let Some(o) = old {
        host.select_object(hdc, o);
    }
    host.release_dc(hwnd, hdc);
    cells
}

fn monitor_work_area(host: &dyn HostApi, hwnd: Hwnd) -> wui::Rect {
    host.monitor_work_area(hwnd)
}

fn draw(hwnd: Hwnd, state: &Arc<HudState>) {
    let host = state.host.as_ref();
    let Some((hdc, token)) = host.begin_paint(hwnd) else {
        return;
    };
    let cfg = state.effective();
    let (pad, line_h, _fpx, _scale) = hud_metrics(host, &cfg, hwnd);
    let rect = host.client_rect(hwnd).unwrap_or(wui::Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    });
    let brush = {
        let mut guard = lock_or(&state.bg_brush);
        if guard.is_none() {
            *guard = Some(host.create_solid_brush(BG));
        }
        guard.unwrap()
    };
    host.fill_rect(hdc, &rect, brush);
    host.set_bk_transparent(hdc);
    let font = *lock_or(&state.font);
    let mut old_font = None;
    if let Some(f) = font {
        old_font = Some(host.select_object(hdc, f));
    }
    let mut y = pad;
    let lines = state.build_lines(&cfg);
    let cells = hud_cells_dc(host, hdc, &lines, pad);
    let x_pct_right = pad + cells.label_w + cells.pct_w;
    let x_extra = x_pct_right + cells.gap;
    let x_extra_right = (rect.right - pad).max(x_extra + cells.extra_w);
    for (label, pct, extra, pv) in lines {
        host.set_text_color(hdc, DIM);
        let _ = host.text_out(hdc, pad, y, label);
        let col = match pv {
            Some(v) => color_for(v, 70, 90),
            None => FG,
        };
        host.set_text_color(hdc, col);
        let pw = measure_text_dc(host, hdc, &pct);
        let _ = host.text_out(hdc, x_pct_right - pw, y, &pct);
        if let Some(e) = extra {
            let ew_px = measure_text_dc(host, hdc, &e);
            let x = x_extra_right - ew_px;
            let _ = host.text_out(hdc, x, y, &e);
        }
        y += line_h;
    }
    if let Some(o) = old_font {
        host.select_object(hdc, o);
    }
    host.end_paint(hwnd, token);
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

/// 右键菜单：显示勾选 + 行为开关 + 位置子菜单 + 诊断/配置/恢复/关闭
fn show_menu(hwnd: Hwnd, state: &Arc<HudState>, x: i32, y: i32) {
    let host = state.host.as_ref();
    let cfg = state.effective();
    let Some(menu) = host.menu_popup() else { return };
    let show_vals = [cfg.show_cpu, cfg.show_gpu, cfg.show_vram, cfg.show_ram, cfg.show_cpu_freq, cfg.show_gpu_freq];
    for i in 0..6 {
        menu.append_item(M_SHOW_LABELS[i], M_SHOW[i], show_vals[i]);
    }
    menu.append_separator();
    menu.append_item("游戏中停止监控", M_PAUSE, cfg.pause_in_game);
    menu.append_item("桌面常驻模式", M_DESKTOP_ONLY, cfg.desktop_only);
    menu.append_item("鼠标可穿透", M_CLICK_THROUGH, cfg.click_through);
    menu.append_separator();
    let Some(pos_menu) = host.menu_popup() else { return };
    for i in 0..8 {
        pos_menu.append_item(POS_LABELS[i], M_POS + i, cfg.position == POS_KEYS[i]);
    }
    menu.append_submenu("显示位置", pos_menu);
    menu.append_separator();
    menu.append_item("诊断写日志", M_DIAG, false);
    menu.append_item("打开 config.json", M_OPEN_CFG, false);
    menu.append_item("恢复默认", M_RESET, false);
    menu.append_item("关闭悬浮窗", M_CLOSE, false);
    menu.track_popup(hwnd, x, y);
}

fn handle_command(state: &Arc<HudState>, id: usize) {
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
            if let Err(e) = state.host.open_in_notepad(&state.app_dir.join("config.json")) {
                state.log(&format!("打开 config.json 失败: {}", e));
            }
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

extern "system" fn hud_wndproc(
    hwnd: Hwnd,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    HUD.with(|cell| {
        let state = match cell.borrow().as_ref() {
            Some(s) => s.clone(),
            None => return 0,
        };
        let host = state.host.clone();
        match msg {
            wui::WM_ERASEBKGND => 1,
            wui::WM_PAINT => {
                draw(hwnd, &state);
                0
            }
            wui::WM_TIMER => {
                state.sample();
                host.invalidate_rect(hwnd);
                0
            }
            wui::WM_NCHITTEST => {
                if state.effective().click_through {
                    host.def_window_proc(hwnd, msg, wparam, lparam)
                } else {
                    wui::HTCAPTION
                }
            }
            wui::WM_EXITSIZEMOVE => {
                if let Some(r) = host.window_rect(hwnd) {
                    state.set_custom_pos(r.left, r.top);
                }
                0
            }
            wui::WM_NCRBUTTONUP => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                show_menu(hwnd, &state, x, y);
                0
            }
            wui::WM_CONTEXTMENU => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let (x, y) = if x == -1 && y == -1 {
                    host.window_rect(hwnd)
                        .map(|r| (r.left + 20, r.top + 20))
                        .unwrap_or((0, 0))
                } else {
                    (x, y)
                };
                show_menu(hwnd, &state, x, y);
                0
            }
            wui::WM_COMMAND => {
                handle_command(&state, wparam & 0xFFFF);
                0
            }
            wui::WM_CLOSE => {
                let _ = host.destroy_window(hwnd);
                0
            }
            wui::WM_DESTROY => {
                *lock_or(&state.hwnd) = None;
                state.signal_stop();
                host.post_quit_message(0);
                0
            }
            _ => host.def_window_proc(hwnd, msg, wparam, lparam),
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
    let host = state.host.clone();
    HUD.with(|cell| *cell.borrow_mut() = Some(state.clone()));
    host.set_thread_dpi_awareness();
    let class = match host.register_class_with_retry("WBOX_rs_desktop_hud", hud_wndproc) {
        Ok(c) => c,
        Err(e) => {
            state.log(&format!("{}，HUD 线程退出", e));
            return;
        }
    };
    let cfg = state.effective();
    let layer_parent = if cfg.desktop_only {
        find_desktop_workerw(host.as_ref())
    } else {
        None
    };
    state.log(&format!(
        "HUD 创建模式: desktop_only={} workerw_found={} parent={:?}",
        cfg.desktop_only,
        layer_parent.is_some(),
        layer_parent,
    ));
    let mut ex = wui::WS_EX_LAYERED | wui::WS_EX_TOOLWINDOW;
    if layer_parent.is_none() {
        ex |= wui::WS_EX_TOPMOST;
    }
    if cfg.click_through {
        ex |= wui::WS_EX_TRANSPARENT;
    }
    let (pad, line_h, fpx, _scale) = hud_metrics(host.as_ref(), &cfg, 0);
    let _ = (pad, line_h);
    let child_mode = layer_parent.is_some();
    let create = |ex: u32, style: u32, parent: Option<Hwnd>| {
        host.create_window(&class, "WBOX-rs HUD", ex, style, parent, 160, line_h + 24)
    };
    let (hwnd, ex_used) = match create(
        ex,
        if child_mode { wui::WS_CHILD } else { wui::WS_POPUP },
        layer_parent,
    ) {
        Ok(h) => (h, ex),
        Err(e) => {
            state.log(&format!(
                "HUD CreateWindowExW 子窗失败: {} child={} parent={:?}",
                e, child_mode, layer_parent
            ));
            if !child_mode {
                return;
            }
            let ex2 = ex;
            match create(ex2, wui::WS_POPUP, None) {
                Ok(h) => {
                    state.log("HUD 子窗创建失败，已回退顶层 + HWND_BOTTOM（顶层分层保持半透明）");
                    (h, ex2)
                }
                Err(e2) => {
                    state.log(&format!("HUD 顶层回退仍失败: {}（线程退出）", e2));
                    return;
                }
            }
        }
    };
    if !state.effective().enabled || state.stopping.load(Ordering::SeqCst) {
        let _ = host.destroy_window(hwnd);
        return;
    }
    *lock_or(&state.hwnd) = Some(hwnd);
    *lock_or(&state.font) = host.make_font(fpx);
    *lock_or(&state.font_px) = fpx;
    let alpha = cfg.opacity.clamp(40, 255) as u8;
    let la_res = host.set_layered_window_alpha(hwnd, alpha);
    state.log(&format!(
        "HUD layered: alpha={} res={:?} ex={:#x} dpi={} font={}px",
        alpha,
        la_res,
        ex_used,
        hud_dpi(host.as_ref(), hwnd),
        fpx
    ));
    state.sample();
    state.place(hwnd);
    let show = !(state.user_hidden.load(Ordering::SeqCst) || state.hidden.load(Ordering::SeqCst));
    host.show_window(hwnd, show);
    lock_or(&state.gpu).set_select("auto");
    state.starting.store(false, Ordering::SeqCst);
    let ms = cfg.refresh_ms.clamp(200, 5000) as u32;
    let sampler_jh = {
        let st = Arc::clone(&state);
        std::thread::spawn(move || sampler_thread(st, hwnd))
    };
    state.log(&format!(
        "桌面监控悬浮窗已启动（{}ms 刷新，穿透={}，位置={}，采样线程独立）",
        ms, cfg.click_through, cfg.position
    ));

    while let Some(msg) = host.get_message() {
        if msg.message() == WM_APP_REFRESH {
            state.apply_window_refresh(hwnd);
            continue;
        }
        if msg.message() == WM_APP_SAMPLE {
            let cfg = state.effective();
            let (need_w, need_h) = state.desired_size(hwnd, &cfg);
            let (cur_w, cur_h) = host
                .client_rect(hwnd)
                .map(|r| (r.right - r.left, r.bottom - r.top))
                .unwrap_or((0, 0));
            if should_relayout(cur_w, cur_h, need_w, need_h) {
                state.place(hwnd);
            }
            host.invalidate_rect(hwnd);
            continue;
        }
        host.dispatch_message(&msg);
    }
    state.signal_stop();
    let _ = sampler_jh.join();
    *lock_or(&state.hwnd) = None;
    *lock_or(&state.adl) = None;
    *lock_or(&state.perf) = None;
    if let Some(f) = lock_or(&state.font).take() {
        host.delete_object(f);
    }
    if let Some(b) = lock_or(&state.bg_brush).take() {
        host.delete_object(b);
    }
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(DesktopHudPlugin {
        cfg: DesktopHudConf::default(),
        state: None,
        session_pause: SessionPause::default(),
        exit_grace_sec: 180,
        app_dir: None,
        pipe_name: wbox_core::config::PIPE_NAME.to_string(),
        host: Arc::new(NullHost),
    })
}

/// 采样线程（对齐生产 v1.6.0 三段模型的「采样线程」）：
/// 只做 PDH/ADL/DXGI 采样并 PostMessage 通知，绝不触碰窗口与消息循环。
/// stop_wake Condvar 支持退出/热重载时毫秒级唤醒退出；游戏期 pause_in_game 时跳过采样。
fn sampler_thread(state: Arc<HudState>, hwnd: Hwnd) {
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
        let _ = state.host.post_message(hwnd, WM_APP_SAMPLE, 0, 0);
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
    pipe_name: String,
    host: HostHandle,
}

impl DesktopHudPlugin {
    fn ensure_state(&mut self, env: &TickEnv) -> &Arc<HudState> {
        if self.state.is_none() {
            let host = self.host.clone();
            let data_dir = env.app_dir.join("data");
            let (prefs, user_hidden) = load_hud_prefs(&data_dir);
            self.app_dir = Some(env.app_dir.to_path_buf());
            let panel_keys = match panel_keys_from_config_with(host.as_ref(), &self.pipe_name) {
                Ok(keys) => keys,
                Err(e) => {
                    env.log.write(
                        "desktop_hud",
                        &format!("读取面板显式键失败（守护未连接，按运行期偏好工作）: {}", e),
                    );
                    std::collections::HashSet::new()
                }
            };
            self.state = Some(Arc::new(HudState {
                cfg: Mutex::new(self.cfg.clone()),
                prefs: Mutex::new(prefs),
                panel_keys: Mutex::new(panel_keys),
                effective_cfg: Mutex::new(None),
                dirty: AtomicBool::new(false),
                user_hidden: AtomicBool::new(user_hidden),
                app_dir: env.app_dir.to_path_buf(),
                data_dir,
                pipe_name: self.pipe_name.clone(),
                host: host.clone(),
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
                gpu: Mutex::new(host.gpu_sampler()),
                cpu_base: Mutex::new(None),
                perf: Mutex::new(None),
                gpu_freq_cache: Mutex::new((None, None)),
                adl: Mutex::new(None),
                adl_try: Mutex::new(None),
                sample_count: AtomicU32::new(0),
                last_place_sig: Mutex::new(String::new()),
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
    fn version(&self) -> &'static str {
        "1.2.11"
    }
    fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn on_config(&mut self, cfg: &Config) {
        let was_enabled = self.cfg.enabled;
        self.cfg = cfg.desktop_hud.clone();
        self.exit_grace_sec = cfg.exit_grace_sec.max(1);
        self.pipe_name = cfg.pipe_name.clone();
        // v1.7.4 对齐：config 变了就重读面板写过的键集合（生产 _cfg_mtime/_panel_keys）
        if let Some(s) = self.state.as_ref() {
            match panel_keys_from_config_with(s.host.as_ref(), &s.pipe_name) {
                Ok(keys) => {
                    *lock_or(&s.panel_keys) = keys;
                    s.invalidate_effective();
                }
                Err(e) => {
                    s.log(&format!("刷新面板显式键失败（守护未连接，保留原值）: {}", e));
                }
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
                    let _ = s.host.post_message(h, wui::WM_CLOSE, 0, 0);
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
            if let Some(h) = lock_or(&s.hwnd).take() {
                let _ = s.host.post_message(h, wui::WM_CLOSE, 0, 0);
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

    fn test_cfg_path<P: AsRef<std::path::Path>>(dir: P) -> std::path::PathBuf {
        dir.as_ref().join("config.json")
    }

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

    struct MockDaemon {
        state: Mutex<serde_json::Value>,
        patches: Mutex<Vec<serde_json::Value>>,
    }

    impl MockDaemon {
        fn from_config_file(dir: &std::path::Path) -> Self {
            let state = std::fs::read_to_string(test_cfg_path(&dir))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            MockDaemon {
                state: Mutex::new(state),
                patches: Mutex::new(Vec::new()),
            }
        }
    }

    impl HostApi for MockDaemon {
        fn daemon_request(
            &self,
            _pipe_name: &str,
            request: &serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            match request.get("cmd").and_then(|v| v.as_str()) {
                Some("config_get") => Ok(serde_json::json!({
                    "ok": true,
                    "config": self.state.lock().unwrap().clone(),
                    "issues": []
                })),
                Some("config_patch") => {
                    let mut state = self.state.lock().unwrap();
                    if !state.is_object() {
                        *state = serde_json::json!({});
                    }
                    for item in request["items"].as_array().cloned().unwrap_or_default() {
                        let path = item["path"].as_array().cloned().unwrap_or_default();
                        let value = item["value"].clone();
                        let mut cur = &mut *state;
                        for (i, seg) in path.iter().enumerate() {
                            let key = seg.as_str().unwrap_or("");
                            if i + 1 == path.len() {
                                if let Some(obj) = cur.as_object_mut() {
                                    obj.insert(key.to_string(), value.clone());
                                }
                            } else {
                                if !cur.is_object() {
                                    *cur = serde_json::json!({});
                                }
                                let obj = cur.as_object_mut().unwrap();
                                cur = obj.entry(key.to_string()).or_insert_with(|| serde_json::json!({}));
                            }
                        }
                    }
                    self.patches.lock().unwrap().push(request.clone());
                    Ok(serde_json::json!({
                        "ok": true,
                        "config": state.clone(),
                        "issues": []
                    }))
                }
                other => Err(format!("unexpected cmd: {:?}", other)),
            }
        }
    }

    fn test_hud_state(
        dir: &std::path::Path,
        user_hidden: bool,
    ) -> (std::sync::Arc<HudState>, std::sync::Arc<MockDaemon>) {
        use std::sync::atomic::AtomicBool;
        let daemon = std::sync::Arc::new(MockDaemon::from_config_file(dir));
        let state = std::sync::Arc::new(HudState {
            cfg: Mutex::new(DesktopHudConf::default()),
            prefs: Mutex::new(serde_json::Map::new()),
            panel_keys: Mutex::new(std::collections::HashSet::new()),
            effective_cfg: Mutex::new(None),
            dirty: AtomicBool::new(false),
            user_hidden: AtomicBool::new(user_hidden),
            app_dir: dir.to_path_buf(),
            data_dir: dir.join("data"),
            pipe_name: wbox_core::config::PIPE_NAME.to_string(),
            host: daemon.clone(),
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
            gpu: Mutex::new(daemon.gpu_sampler()),
            cpu_base: Mutex::new(None),
            perf: Mutex::new(None),
            gpu_freq_cache: Mutex::new((None, None)),
            adl: Mutex::new(None),
            adl_try: Mutex::new(None),
            sample_count: AtomicU32::new(0),
            last_place_sig: Mutex::new(String::new()),
            log: wbox_core::events::EventLog::new(dir),
        });
        (state, daemon)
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
        let (state, _daemon) = test_hud_state(&dir, true);
        let mut plugin_cfg = DesktopHudConf::default();
        plugin_cfg.enabled = true; // 模拟 was_enabled 已经为 true 的热重载
        let mut plugin = DesktopHudPlugin {
            cfg: plugin_cfg,
            state: Some(state.clone()),
            session_pause: SessionPause::default(),
            exit_grace_sec: 180,
            app_dir: Some(dir.clone()),
            pipe_name: wbox_core::config::PIPE_NAME.to_string(),
            host: Arc::new(NullHost),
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
    fn set_pref_overrides_panel_keys_and_writes_via_daemon_pipe() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-menu-override-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let original = r#"{"desktop_hud_enabled":true,"desktop_hud":{"show_cpu":true,"position":"bottom-center","click_through":false}}"#;
        std::fs::write(test_cfg_path(&dir), original).unwrap();
        let (state, daemon) = test_hud_state(&dir, false);
        *state.panel_keys.lock().unwrap() =
            panel_keys_from_config_with(daemon.as_ref(), &state.pipe_name).unwrap();
        state.cfg.lock().unwrap().position = "bottom-center".into();

        state.set_pref("show_cpu", serde_json::json!(false));
        state.set_pref("position", serde_json::json!("top-right"));
        state.set_pref("click_through", serde_json::json!(true));

        let eff = state.effective();
        assert!(!eff.show_cpu, "右键取消 show_cpu 必须立即生效，不得被 panel_keys 屏蔽");
        assert_eq!(eff.position, "top-right");
        assert!(eff.click_through);

        // 配置变更经守护 config_patch 请求发出，插件自身不直接改 config.json
        let patches = daemon.patches.lock().unwrap();
        assert_eq!(patches.len(), 3, "三次 set_pref 应发出三条 config_patch 命令");
        assert!(patches.iter().all(|p| p["cmd"] == "config_patch"));
        let state_v = daemon.state.lock().unwrap().clone();
        assert_eq!(state_v["desktop_hud"]["show_cpu"], serde_json::json!(false));
        assert_eq!(state_v["desktop_hud"]["position"], serde_json::json!("top-right"));
        assert_eq!(state_v["desktop_hud"]["click_through"], serde_json::json!(true));
        assert_eq!(
            std::fs::read_to_string(test_cfg_path(&dir)).unwrap(),
            original,
            "插件不得回退直写 config.json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_config_requires_daemon_and_never_writes_file() {
        struct FailTransport;
        impl HostApi for FailTransport {
            fn daemon_request(
                &self,
                _pipe: &str,
                _req: &serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                Err("守护未连接".into())
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-pipe-fail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let original = r#"{"desktop_hud":{"show_cpu":true}}"#;
        std::fs::write(test_cfg_path(&dir), original).unwrap();
        let err = patch_config_desktop_hud_with(
            &FailTransport,
            wbox_core::config::PIPE_NAME,
            &[("show_cpu", serde_json::json!(false))],
            None,
        )
        .unwrap_err();
        assert!(err.contains("守护未连接"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(test_cfg_path(&dir)).unwrap(),
            original,
            "守护未连接时严禁回退直写 config.json"
        );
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
        let original = r#"{"desktop_hud_enabled":true,"desktop_hud":{"show_cpu":false,"position":"bottom-left"}}"#;
        std::fs::write(test_cfg_path(&dir), original).unwrap();
        let (state, daemon) = test_hud_state(&dir, false);
        {
            let mut c = state.cfg.lock().unwrap();
            c.show_cpu = false;
            c.position = "bottom-left".into();
        }
        *state.panel_keys.lock().unwrap() =
            panel_keys_from_config_with(daemon.as_ref(), &state.pipe_name).unwrap();
        state.reset_prefs();

        let eff = state.effective();
        assert!(eff.show_cpu);
        assert_eq!(eff.position, "top-right");
        let state_v = daemon.state.lock().unwrap().clone();
        assert_eq!(state_v["desktop_hud"]["show_cpu"], serde_json::json!(true));
        assert_eq!(state_v["desktop_hud"]["position"], serde_json::json!("top-right"));
        assert_eq!(
            std::fs::read_to_string(test_cfg_path(&dir)).unwrap(),
            original,
            "reset_prefs 必须经守护 config_patch，不直写 config.json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_close_disables_desktop_hud_via_daemon_pipe() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-menu-close-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let original = r#"{"desktop_hud_enabled":true,"desktop_hud":{"show_cpu":true}}"#;
        std::fs::write(test_cfg_path(&dir), original).unwrap();
        let (state, daemon) = test_hud_state(&dir, false);
        state.set_pref("hidden", serde_json::json!(true));
        assert!(state.user_hidden.load(Ordering::SeqCst));
        let state_v = daemon.state.lock().unwrap().clone();
        assert_eq!(state_v["desktop_hud_enabled"], serde_json::json!(false));
        assert_eq!(
            std::fs::read_to_string(test_cfg_path(&dir)).unwrap(),
            original,
            "hidden 关闭必须经守护 config_patch，不直写 config.json"
        );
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
    fn stop_wake_wakes_waiter_immediately() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-hud-stop-wake-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let (state, _daemon) = test_hud_state(&dir, false);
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
