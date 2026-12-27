// 托盘图标：与正式版刻意区分（v0.7.9）
//   正式版 icon-light.ico / icon-dark.ico 是「黑/白底板 + W」；测试版改用 assets/icon-test.ico：
//   同一套几何帧（16…256 与正式版逐帧同尺寸）只把底板改成 Rust 橙、W 保持白，
//   纯字形帧（16/20/24）整枚字形改成橙 W。橙色在两套主题下都够醒目，故不再分浅深两套。
//   帧口径仍与生产一致：LoadImageW(16) 精确取 16 帧，窗口/任务栏走 16 与 32 两帧。
//   3) 生产 tip 固定 'WBOX'。

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub const TRAY_TIP: &str = "WBOX";

/// 处理本线程的 Win32 消息。tray-icon 在创建 TrayIcon 的线程上建了一个隐藏
/// 窗口收 Shell 回调；不跑消息泵，WM_USER_TRAYICON 永远到不了 tray_proc，
/// 右键自然不会弹 TrackPopupMenu。返回本轮处理的消息数（测试用）。
pub fn pump_messages() -> usize {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    let mut n = 0usize;
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            n += 1;
        }
    }
    n
}

const ICON_TEST: &[u8] = include_bytes!("../assets/icon-test.ico");
const ICON_LIGHT: &[u8] = include_bytes!("../assets/icon-light.ico");
/// 生产 LoadImageW 请求的尺寸
const FRAME_PX: u32 = 16;

/// C23：安装时二选一的图标套件。`Red` 是测试版特色（icon-test.ico），
/// `Black` 走正式版浅色套（icon-light.ico，黑底白 W）。不再按系统明暗切到
/// icon-dark.ico（白底黑 W）；"黑色"选项始终是这一枚。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IconStyle {
    Red,
    Black,
}

impl IconStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            IconStyle::Red => "red",
            IconStyle::Black => "black",
        }
    }

    pub fn parse(s: &str) -> Self {
        if s.trim().eq_ignore_ascii_case("black") {
            IconStyle::Black
        } else {
            IconStyle::Red
        }
    }
}

pub fn icon_style(cfg_path: &Path) -> IconStyle {
    let v = std::fs::read_to_string(cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let s = v
        .as_ref()
        .and_then(|r| r.get("icon_style"))
        .and_then(|x| x.as_str())
        .unwrap_or("red");
    IconStyle::parse(s)
}

/// 从 ico 容器里取最合适的那一帧原始字节：精确命中 > 大于目标的最近 > 小于目标的最近。
/// （Windows 的 LoadImageW 优先用精确尺寸帧，没有才缩放；这里对齐同一取舍。）
fn frame_bytes<'a>(ico: &'a [u8], want: u32) -> Option<&'a [u8]> {
    if ico.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut exact: Option<&[u8]> = None;
    let mut bigger: Option<(u32, &[u8])> = None;
    let mut smaller: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let o = 6 + 16 * i;
        if o + 16 > ico.len() {
            break;
        }
        let w = match ico[o] {
            0 => 256,
            b => b as u32,
        };
        let len = u32::from_le_bytes([ico[o + 8], ico[o + 9], ico[o + 10], ico[o + 11]]) as usize;
        let off = u32::from_le_bytes([ico[o + 12], ico[o + 13], ico[o + 14], ico[o + 15]]) as usize;
        let end = off.checked_add(len)?;
        if end > ico.len() {
            continue;
        }
        let data = &ico[off..end];
        if w == want {
            exact = Some(data);
        } else if w > want {
            if bigger.map(|(bw, _)| w < bw).unwrap_or(true) {
                bigger = Some((w, data));
            }
        } else if smaller.map(|(bw, _)| w > bw).unwrap_or(true) {
            smaller = Some((w, data));
        }
    }
    exact.or(bigger.map(|(_, d)| d)).or(smaller.map(|(_, d)| d))
}

/// 轻量纯 PNG → RGBA 解码（仅依赖已有 flate2，彻底移除 image crate）。
/// 支持 8-bit 非交错 PNG（color_type 6=RGBA / 2=RGB / 3=Indexed / 4=GrayAlpha / 0=Gray）。
fn decode_png_rgba(data: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    if data.len() < 8 || &data[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("非 PNG 帧".into());
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();
    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let ctype = &data[pos + 4..pos + 8];
        let body_start = pos + 8;
        let body_end = body_start.checked_add(len).ok_or("PNG chunk 长度溢出")?;
        if body_end + 4 > data.len() {
            return Err("PNG 数据截断".into());
        }
        let body = &data[body_start..body_end];
        match ctype {
            b"IHDR" => {
                if body.len() < 13 {
                    return Err("IHDR 过短".into());
                }
                width = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                height = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let bit_depth = body[8];
                color_type = body[9];
                if bit_depth != 8 || body[12] != 0 {
                    return Err(format!("不支持的 PNG 格式: depth={} interlace={}", bit_depth, body[12]));
                }
            }
            b"PLTE" => {
                for ch in body.chunks_exact(3) {
                    palette.push([ch[0], ch[1], ch[2]]);
                }
            }
            b"tRNS" => trns.extend_from_slice(body),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        pos = body_end + 4;
    }
    if width == 0 || height == 0 {
        return Err("PNG 缺少有效 IHDR".into());
    }
    let bpp: usize = match color_type {
        6 => 4,
        2 => 3,
        4 => 2,
        0 | 3 => 1,
        other => return Err(format!("不支持的 PNG color_type={}", other)),
    };
    let stride = (width as usize) * bpp;
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(idat.as_slice())
        .read_to_end(&mut raw)
        .map_err(|e| format!("PNG zlib 解压失败: {}", e))?;
    if raw.len() < (stride + 1) * (height as usize) {
        return Err("PNG 像素数据不足".into());
    }
    let mut prev = vec![0u8; stride];
    let mut cur = vec![0u8; stride];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    let paeth = |a: u8, b: u8, c: u8| -> u8 {
        let (a, b, c) = (a as i32, b as i32, c as i32);
        let p = a + b - c;
        let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
        if pa <= pb && pa <= pc { a as u8 } else if pb <= pc { b as u8 } else { c as u8 }
    };
    for y in 0..height as usize {
        let row = &raw[y * (stride + 1)..(y + 1) * (stride + 1)];
        let filter = row[0];
        let src = &row[1..];
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            cur[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(a),
                2 => src[i].wrapping_add(b),
                3 => src[i].wrapping_add(((a as u16 + b as u16) / 2) as u8),
                4 => src[i].wrapping_add(paeth(a, b, c)),
                f => return Err(format!("未知 PNG filter={}", f)),
            };
        }
        match color_type {
            6 => rgba.extend_from_slice(&cur),
            2 => {
                for px in cur.chunks_exact(3) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            4 => {
                for px in cur.chunks_exact(2) {
                    rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            0 => {
                for &g in &cur {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            3 => {
                for &idx in &cur {
                    let rgb = palette.get(idx as usize).copied().unwrap_or([0, 0, 0]);
                    let alpha = trns.get(idx as usize).copied().unwrap_or(255);
                    rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
                }
            }
            _ => unreachable!(),
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    Ok((rgba, width, height))
}

/// 把帧字节解成 RGBA。ico 内 16/32 帧均为 PNG，直接解码；尺寸不符时做轻量缩放兜底。
fn decode_frame(data: &[u8], want: u32) -> Result<(Vec<u8>, u32, u32), String> {
    let (rgba, w, h) = decode_png_rgba(data)?;
    if w == want && h == want {
        return Ok((rgba, w, h));
    }
    let mut scaled = vec![0u8; (want as usize) * (want as usize) * 4];
    for dy in 0..want {
        let sy = (dy * h / want).min(h - 1);
        for dx in 0..want {
            let sx = (dx * w / want).min(w - 1);
            let si = ((sy * w + sx) * 4) as usize;
            let di = ((dy * want + dx) * 4) as usize;
            scaled[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
        }
    }
    Ok((scaled, want, want))
}

fn load_icon(style: IconStyle) -> Result<Icon, String> {
    let (rgba, w, h) = icon_rgba(style, FRAME_PX)?;
    Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string())
}

/// 取指定尺寸帧的 RGBA（托盘要 16、窗口/任务栏按钮要 32，与生产 LoadImageW 的两种口径一致）。
/// C23：red=icon-test.ico，black=icon-light.ico；不再读取明暗主题。
pub fn icon_rgba(style: IconStyle, px: u32) -> Result<(Vec<u8>, u32, u32), String> {
    let ico = match style {
        IconStyle::Red => ICON_TEST,
        IconStyle::Black => ICON_LIGHT,
    };
    let frame = frame_bytes(ico, px).ok_or_else(|| format!("ico 里没有 {}×{} 帧", px, px))?;
    decode_frame(frame, px)
}

/// 把当前图标风格设置到窗口（WM_SETICON 的 16/32 两帧）。直接把 ico 原始 PNG 帧交给
/// CreateIconFromResourceEx，省掉解码再重编码 PNG 与整个 image crate。
pub fn apply_window_icons(
    hwnd: windows::Win32::Foundation::HWND,
    style: IconStyle,
) -> bool {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, SendMessageW, HICON, ICON_BIG, ICON_SMALL, LR_DEFAULTCOLOR,
        WM_SETICON,
    };
    fn hicon(style: IconStyle, px: u32) -> Option<HICON> {
        let ico = match style {
            IconStyle::Red => ICON_TEST,
            IconStyle::Black => ICON_LIGHT,
        };
        let png = frame_bytes(ico, px)?;
        unsafe {
            CreateIconFromResourceEx(
                png,
                true,
                0x0003_0000,
                px as i32,
                px as i32,
                LR_DEFAULTCOLOR,
            )
            .ok()
        }
    }
    let small = match hicon(style, 16) {
        Some(h) => h,
        None => return false,
    };
    let big = match hicon(style, 32) {
        Some(h) => h,
        None => {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(small);
            }
            return false;
        }
    };
    unsafe {
        let prev_sm = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(small.0 as isize)),
        );
        if prev_sm.0 != 0 && prev_sm.0 != small.0 as isize {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(HICON(
                prev_sm.0 as *mut core::ffi::c_void,
            ));
        }
        let prev_big = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(big.0 as isize)),
        );
        if prev_big.0 != 0 && prev_big.0 != big.0 as isize {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(HICON(
                prev_big.0 as *mut core::ffi::c_void,
            ));
        }
    }
    true
}

fn utf16_trunc(s: &str, max_units: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(max_units + 1);
    for c in s.chars() {
        let mut buf = [0u16; 2];
        let units = c.encode_utf16(&mut buf);
        if out.len() + units.len() > max_units {
            break;
        }
        out.extend_from_slice(units);
    }
    out
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub enum TrayAction {
    None,
    OpenPanel,
    Quit,
}

/// 托盘句柄：持有 TrayIcon 保活，并记住当前图标风格以便配置热加载时换图
pub struct Tray {
    inner: TrayIcon,
    style: IconStyle,
}

impl Tray {
    /// C23：图标风格变化时换托盘图（生产 set_icon → NIM_MODIFY）。配置热加载后调用。
    /// 返回新风格用于日志；不改明暗主题。
    pub fn sync_icon_style(&mut self, cfg_path: &Path) -> Option<IconStyle> {
        let style = icon_style(cfg_path);
        if style == self.style {
            return None;
        }
        match load_icon(style) {
            Ok(icon) => {
                if let Err(e) = self.inner.set_icon(Some(icon)) {
                    eprintln!("[tray] 换图失败: {}", e);
                    return None;
                }
                self.style = style;
                Some(style)
            }
            Err(e) => {
                eprintln!("[tray] 取帧失败: {}", e);
                None
            }
        }
    }

    /// 托盘气泡通知（生产 panel 的 tray_icon.balloon：NIM_MODIFY + NIF_INFO）。
    /// tray-icon 0.27 的 uID 是原子计数自增（单图标=首枚），uid 不确定时 0..4 逐个试。
    pub fn balloon(&self, title: &str, text: &str) {
        use windows::Win32::UI::Shell::{
            Shell_NotifyIconW, NIM_MODIFY, NIF_INFO, NOTIFYICONDATAW,
        };
        let hwnd = windows::Win32::Foundation::HWND(self.inner.window_handle());
        let mut title_w = utf16_trunc(title, 63);
        title_w.resize(64, 0);
        let mut info_w = utf16_trunc(text, 255);
        info_w.resize(256, 0);
        for uid in 0u32..4 {
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = uid;
            nid.uFlags = NIF_INFO;
            nid.szInfoTitle = title_w.clone().try_into().unwrap();
            nid.szInfo = info_w.clone().try_into().unwrap();
            nid.dwInfoFlags = windows::Win32::UI::Shell::NIIF_NONE;
            let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() };
            if ok {
                return;
            }
        }
        eprintln!("[tray] 气泡通知未送达（uid 枚举失败）");
    }
}

/// 右键菜单：对齐正式版「打开设置 / 退出」。
fn build_menu() -> Result<Menu, String> {
    let menu = Menu::new();
    let _open = MenuItem::with_id("open", "打开设置", true, None);
    let _quit = MenuItem::with_id("quit", "退出", true, None);
    menu.append_items(&[&_open, &_quit])
        .map_err(|e| format!("托盘菜单构建失败: {}", e))?;
    Ok(menu)
}

/// 构建托盘（必须持有返回值保活；菜单事件由 poll_events 拉取）
pub fn build(cfg_path: &Path) -> Result<Tray, String> {
    let style = icon_style(cfg_path);
    let icon = load_icon(style)?;
    let menu = build_menu()?;
    let inner = TrayIconBuilder::new()
        .with_tooltip(TRAY_TIP)
        .with_icon(icon)
        .with_menu(Box::new(menu))
        // 左键叫回设置窗口（对齐正式版）；右键才弹菜单
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(Tray { inner, style })
}

/// 非阻塞拉取菜单事件（骨架阶段不做完整面板，只区分 open/quit）
pub fn poll_events() -> TrayAction {
    for ev in MenuEvent::receiver().try_iter() {
        match ev.id().as_ref() {
            "open" => return TrayAction::OpenPanel,
            "quit" => return TrayAction::Quit,
            _ => {}
        }
    }
    let mut open = false;
    for ev in TrayIconEvent::receiver().try_iter() {
        match ev {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
                open = true;
            }
            _ => {}
        }
    }
    if open {
        return TrayAction::OpenPanel;
    }
    TrayAction::None
}

// ---------------- 残影清理（方案 A：经典通知区精确 NIM_DELETE，失败回退 nudge） ----------------
// 被强杀的进程没机会 NIM_DELETE，通知区留下死图标，只有真实指针扫过才掉。
// 四种「通知 explorer 重画」的做法在生产实测全无效（NIM_ADD/NIM_DELETE 临时图标、
// WM_SETTINGCHANGE、RedrawWindow、投递 WM_MOUSEMOVE），所以旧方案替用户扫一遍指针。
// 方案 A 在 Win10 19045 x64 实测：Shell_TrayWnd > TrayNotifyWnd > SysPager > ToolbarWindow32
// 与 NotifyIconOverflowWindow > ToolbarWindow32 均为经典工具栏；TBBUTTON(x64, 32B) 的 dwData
// 位于偏移 16，指向 explorer 内存中的 TRAYDATA，其中 hwnd 在偏移 0、uID 在偏移 8。
// 仅对 hwnd != 0 且 !IsWindow(hwnd) 的失效条目调用 Shell_NotifyIconW(NIM_DELETE)，不移动光标；
// 每轮重新读取 TB_BUTTONCOUNT 并逆序遍历，避免删除缩容导致索引越界；某轮稳定无失效图标即完成，
// 只有 NIM_DELETE 返回失败、找不到经典工具栏或跨进程读取持续失败时才回退旧 nudge（带空闲保护）。

const NUDGE_IDLE_BEFORE: f64 = 1.2;
const NUDGE_STEP_PX: i32 = 8;
const NUDGE_STEP_SLEEP_MS: u64 = 8;
const NUDGE_MAX_POINTS: usize = 40;
const NUDGE_STARTUP_RETRIES: u32 = 3;
const NUDGE_RETRY_DELAY_MS: u64 = 1500;
/// 会话后首次扫描延迟 2s（避开小飞机/GamePP 收尾窗口），之后非空闲时再按 2s/5s/10s 重试。
const AFTER_SESSION_DELAYS_MS: [u64; 4] = [2000, 2000, 5000, 10000];
/// 经典任务栏 ToolbarWindow32 的 TBBUTTON/TRAYDATA 偏移（Win10 19045 x64 实测）。
const TB_BUTTONCOUNT_MSG: u32 = 0x0400 + 24;
const TB_GETBUTTON_MSG: u32 = 0x0400 + 23;
const TBBUTTON_X64_SIZE: usize = 32;
const TBBUTTON_DWDATA_OFFSET: usize = 16;
const TRAYDATA_READ_SIZE: usize = 16;
const TRAYDATA_UID_OFFSET: usize = 8;
const REMOTE_BUF_SIZE: usize = 0x100;
/// 经典通知区单栏扫描最多轮次：删除失效图标后需再跑一轮确认稳定，另留余量应对 Explorer 异步变化。
const SCAN_PASS_MAX: usize = 4;

/// 会话后残影扫描代际计数：新会话开始或再次触发会话结束会递增，旧扫描线程立即放弃。
static SESSION_NUDGE_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PruneStats {
    toolbars: usize,
    buttons: usize,
    live: usize,
    dead: usize,
    zero_hwnd: usize,
    deleted: usize,
    failed_deletes: usize,
}

fn parse_tbbutton_dwdata(data: &[u8]) -> Option<u64> {
    if data.len() < TBBUTTON_X64_SIZE {
        return None;
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&data[TBBUTTON_DWDATA_OFFSET..TBBUTTON_DWDATA_OFFSET + 8]);
    Some(u64::from_le_bytes(raw))
}

fn parse_traydata_identity(data: &[u8]) -> Option<(u64, u32)> {
    if data.len() < TRAYDATA_READ_SIZE {
        return None;
    }
    let mut hwnd = [0u8; 8];
    hwnd.copy_from_slice(&data[0..8]);
    let mut uid = [0u8; 4];
    uid.copy_from_slice(&data[TRAYDATA_UID_OFFSET..TRAYDATA_UID_OFFSET + 4]);
    Some((u64::from_le_bytes(hwnd), u32::from_le_bytes(uid)))
}

struct OwnedHandle(windows::Win32::Foundation::HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

struct RemoteBuffer<'a> {
    process: &'a OwnedHandle,
    ptr: *mut core::ffi::c_void,
}

impl Drop for RemoteBuffer<'_> {
    fn drop(&mut self) {
        use windows::Win32::System::Memory::{VirtualFreeEx, MEM_RELEASE};
        unsafe {
            let _ = VirtualFreeEx(self.process.0, self.ptr, 0, MEM_RELEASE);
        }
    }
}

/// 收集经典通知区工具栏：优先 SysPager>ToolbarWindow32，兼容 TrayNotifyWnd>ToolbarWindow32，
/// 并包含 NotifyIconOverflowWindow>ToolbarWindow32。去重后返回。
fn find_classic_toolbars() -> Vec<windows::Win32::Foundation::HWND> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, FindWindowW};
    let cls = |s: &str| to_wide(s);
    let (c_shell, c_notify, c_pager, c_bar, c_overflow) = (
        cls("Shell_TrayWnd"),
        cls("TrayNotifyWnd"),
        cls("SysPager"),
        cls("ToolbarWindow32"),
        cls("NotifyIconOverflowWindow"),
    );
    let mut out: Vec<windows::Win32::Foundation::HWND> = Vec::new();
    let mut push = |h: windows::Win32::Foundation::HWND| {
        if !h.0.is_null() && !out.iter().any(|x| x.0 == h.0) {
            out.push(h);
        }
    };
    unsafe {
        if let Ok(tray) = FindWindowW(PCWSTR::from_raw(c_shell.as_ptr()), PCWSTR::null()) {
            if let Ok(notify) =
                FindWindowExW(Some(tray), None, PCWSTR::from_raw(c_notify.as_ptr()), PCWSTR::null())
            {
                if let Ok(pager) = FindWindowExW(
                    Some(notify),
                    None,
                    PCWSTR::from_raw(c_pager.as_ptr()),
                    PCWSTR::null(),
                ) {
                    if let Ok(h) = FindWindowExW(
                        Some(pager),
                        None,
                        PCWSTR::from_raw(c_bar.as_ptr()),
                        PCWSTR::null(),
                    ) {
                        push(h);
                    }
                }
                if let Ok(h) = FindWindowExW(
                    Some(notify),
                    None,
                    PCWSTR::from_raw(c_bar.as_ptr()),
                    PCWSTR::null(),
                ) {
                    push(h);
                }
            }
        }
        if let Ok(overflow) = FindWindowW(PCWSTR::from_raw(c_overflow.as_ptr()), PCWSTR::null()) {
            if let Ok(h) = FindWindowExW(
                Some(overflow),
                None,
                PCWSTR::from_raw(c_bar.as_ptr()),
                PCWSTR::null(),
            ) {
                push(h);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrayEntry {
    hwnd: u64,
    uid: u32,
    alive: bool,
}

enum EntryRead {
    Read(TrayEntry),
    /// TB_GETBUTTON 返回 0：按钮总数已被 Explorer 异步改变，需要以最新数量重开一轮。
    OutOfRange,
}

trait TrayBarOps {
    fn button_count(&self) -> Result<usize, String>;
    fn read_entry(&self, index: usize) -> Result<EntryRead, String>;
    fn delete_dead(&self, hwnd: u64, uid: u32) -> bool;
}

struct ClassicToolbar<'a> {
    tb: windows::Win32::Foundation::HWND,
    handle: &'a OwnedHandle,
    remote_ptr: *mut core::ffi::c_void,
}

impl TrayBarOps for ClassicToolbar<'_> {
    fn button_count(&self) -> Result<usize, String> {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
        let count = unsafe {
            SendMessageW(self.tb, TB_BUTTONCOUNT_MSG, Some(WPARAM(0)), Some(LPARAM(0)))
        }
        .0;
        if count < 0 {
            return Err(format!(
                "TB_BUTTONCOUNT 返回异常值 {}（hwnd=0x{:x}）",
                count, self.tb.0 as usize
            ));
        }
        Ok(count as usize)
    }

    fn read_entry(&self, index: usize) -> Result<EntryRead, String> {
        use core::ffi::c_void;
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows::Win32::UI::WindowsAndMessaging::{IsWindow, SendMessageW};
        let ok = unsafe {
            SendMessageW(
                self.tb,
                TB_GETBUTTON_MSG,
                Some(WPARAM(index)),
                Some(LPARAM(self.remote_ptr as isize)),
            )
        }
        .0;
        if ok == 0 {
            return Ok(EntryRead::OutOfRange);
        }
        let mut tbb = [0u8; TBBUTTON_X64_SIZE];
        let mut read = 0usize;
        unsafe {
            ReadProcessMemory(
                self.handle.0,
                self.remote_ptr as *const c_void,
                tbb.as_mut_ptr() as *mut c_void,
                TBBUTTON_X64_SIZE,
                Some(&mut read),
            )
        }
        .map_err(|e| format!("读取 TBBUTTON 失败（第 {} 项）：{}", index, e))?;
        if read != TBBUTTON_X64_SIZE {
            return Err(format!("读取 TBBUTTON 长度不足：{}/{}", read, TBBUTTON_X64_SIZE));
        }
        let dw_data = parse_tbbutton_dwdata(&tbb).ok_or_else(|| "TBBUTTON 解析失败".to_string())?;
        if dw_data == 0 {
            return Ok(EntryRead::Read(TrayEntry {
                hwnd: 0,
                uid: 0,
                alive: false,
            }));
        }
        let mut td = [0u8; TRAYDATA_READ_SIZE];
        let mut nread = 0usize;
        unsafe {
            ReadProcessMemory(
                self.handle.0,
                dw_data as *const c_void,
                td.as_mut_ptr() as *mut c_void,
                TRAYDATA_READ_SIZE,
                Some(&mut nread),
            )
        }
        .map_err(|e| format!("读取 TRAYDATA 失败（0x{:x}）：{}", dw_data, e))?;
        if nread != TRAYDATA_READ_SIZE {
            return Err(format!("读取 TRAYDATA 长度不足：{}/{}", nread, TRAYDATA_READ_SIZE));
        }
        let (hwnd_raw, uid) =
            parse_traydata_identity(&td).ok_or_else(|| "TRAYDATA 解析失败".to_string())?;
        if hwnd_raw == 0 {
            return Ok(EntryRead::Read(TrayEntry {
                hwnd: 0,
                uid,
                alive: false,
            }));
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let alive = unsafe { IsWindow(Some(hwnd)).as_bool() };
        Ok(EntryRead::Read(TrayEntry {
            hwnd: hwnd_raw,
            uid,
            alive,
        }))
    }

    fn delete_dead(&self, hwnd_raw: u64, uid: u32) -> bool {
        use core::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIM_DELETE, NOTIFYICONDATAW};
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let nid = NOTIFYICONDATAW {
            cbSize: core::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: uid,
            ..Default::default()
        };
        unsafe { Shell_NotifyIconW(NIM_DELETE, &nid).as_bool() }
    }
}

/// 单栏多趟扫描：每轮重读按钮数与逆序遍历，删除缩容不越界；
/// 某轮 `dead==0 && deleted==0 && failed_deletes==0` 且按钮总数与预期一致才判定稳定完成。
fn scan_bar_passes(bar: &impl TrayBarOps, delete_enabled: bool) -> Result<PruneStats, String> {
    let mut total_deleted = 0usize;
    for pass in 0..SCAN_PASS_MAX {
        let count = bar.button_count()?;
        let mut pass_stats = PruneStats::default();
        let mut restart_reason: Option<String> = None;
        for i in (0..count).rev() {
            match bar.read_entry(i)? {
                EntryRead::OutOfRange => {
                    restart_reason = Some(format!(
                        "TB_GETBUTTON 返回失败（第 {} 项，共 {} 项）",
                        i, count
                    ));
                    break;
                }
                EntryRead::Read(entry) => {
                    pass_stats.buttons += 1;
                    if entry.hwnd == 0 {
                        pass_stats.zero_hwnd += 1;
                        continue;
                    }
                    if entry.alive {
                        pass_stats.live += 1;
                        continue;
                    }
                    pass_stats.dead += 1;
                    if delete_enabled {
                        if bar.delete_dead(entry.hwnd, entry.uid) {
                            pass_stats.deleted += 1;
                        } else {
                            pass_stats.failed_deletes += 1;
                        }
                    }
                }
            }
        }
        total_deleted += pass_stats.deleted;
        if let Some(reason) = restart_reason {
            if pass + 1 == SCAN_PASS_MAX {
                return Err(format!(
                    "{}，连续 {} 轮重试仍未读取成功",
                    reason, SCAN_PASS_MAX
                ));
            }
            continue;
        }
        if !delete_enabled {
            return Ok(PruneStats {
                toolbars: 0,
                buttons: pass_stats.buttons,
                live: pass_stats.live,
                dead: pass_stats.dead,
                zero_hwnd: pass_stats.zero_hwnd,
                deleted: 0,
                failed_deletes: 0,
            });
        }
        if pass_stats.failed_deletes > 0 {
            return Err(format!(
                "Shell_NotifyIconW(NIM_DELETE) 删除失效图标失败 {} 个",
                pass_stats.failed_deletes
            ));
        }
        let count_after = bar.button_count()?;
        let expected_after = count.saturating_sub(pass_stats.deleted);
        let counts_stable = count_after == expected_after;
        if pass_stats.dead == 0
            && pass_stats.deleted == 0
            && pass_stats.failed_deletes == 0
            && counts_stable
        {
            return Ok(PruneStats {
                toolbars: 0,
                buttons: pass_stats.buttons,
                live: pass_stats.live,
                dead: 0,
                zero_hwnd: pass_stats.zero_hwnd,
                deleted: total_deleted,
                failed_deletes: 0,
            });
        }
        if pass + 1 == SCAN_PASS_MAX {
            return Err(format!(
                "通知栏持续变化或仍有失效图标，{} 轮重试后未稳定（已删 {} 个，当前按钮 {} 个，按钮数稳定={}）",
                SCAN_PASS_MAX, total_deleted, count_after, counts_stable
            ));
        }
    }
    Err("通知栏扫描未完成".into())
}

/// 经典通知区精确扫描/清理。`delete_dead=false` 时只读校验（测试用，绝不调用 NIM_DELETE）。
fn scan_classic_tray_icons(delete_dead: bool) -> Result<PruneStats, String> {
    use windows::Win32::System::Memory::{
        VirtualAllocEx, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE,
    };
    use windows::Win32::System::Threading::{
        IsWow64Process, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION,
        PROCESS_VM_READ, PROCESS_VM_WRITE,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    if !cfg!(target_pointer_width = "64") {
        return Err("当前进程非 x64，无法匹配经典任务栏 TBBUTTON 布局".into());
    }
    let toolbars = find_classic_toolbars();
    if toolbars.is_empty() {
        return Err("未找到经典通知区 ToolbarWindow32（非经典任务栏）".into());
    }
    let mut stats = PruneStats {
        toolbars: toolbars.len(),
        ..Default::default()
    };
    for tb in toolbars {
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(tb, Some(&mut pid));
        }
        if pid == 0 {
            return Err(format!("取不到通知栏宿主进程 pid（hwnd=0x{:x}）", tb.0 as usize));
        }
        let raw_handle = unsafe {
            OpenProcess(
                PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            )
        }
        .map_err(|e| format!("OpenProcess 失败（pid={}）：{}", pid, e))?;
        let handle = OwnedHandle(raw_handle);
        let mut wow64 = windows::core::BOOL(0);
        unsafe { IsWow64Process(handle.0, &mut wow64) }
            .map_err(|e| format!("IsWow64Process 失败（pid={}）：{}", pid, e))?;
        if wow64.as_bool() {
            return Err(format!("通知栏宿主进程位数与当前 x64 进程不一致（pid={}）", pid));
        }
        let remote_ptr = unsafe {
            VirtualAllocEx(
                handle.0,
                None,
                REMOTE_BUF_SIZE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if remote_ptr.is_null() {
            return Err(format!("VirtualAllocEx 失败（pid={}）", pid));
        }
        let _remote = RemoteBuffer {
            process: &handle,
            ptr: remote_ptr,
        };
        let bar = ClassicToolbar {
            tb,
            handle: &handle,
            remote_ptr,
        };
        let one = scan_bar_passes(&bar, delete_dead)?;
        stats.buttons += one.buttons;
        stats.live += one.live;
        stats.dead += one.dead;
        stats.zero_hwnd += one.zero_hwnd;
        stats.deleted += one.deleted;
        stats.failed_deletes += one.failed_deletes;
    }
    Ok(stats)
}

/// 优先经典通知区无感精确清理；成功直接结束（不移动光标），失败回退旧 nudge。
/// 返回值 >0 表示本轮清理已结束，0 表示仅回退 nudge 仍未动手（由外层按重试策略继续）。
fn cleanup_tray_once<F, S, N>(log: &F, scan: S, fallback: N) -> usize
where
    F: Fn(String) + ?Sized,
    S: FnOnce() -> Result<PruneStats, String>,
    N: FnOnce() -> usize,
{
    match scan() {
        Ok(st) => {
            log(format!(
                "清理托盘残影：无感精确清理完成（通知栏 {} 个、图标 {} 个、存活 {}、失效 {}、已删 {}、删除失败 {}）",
                st.toolbars, st.buttons, st.live, st.dead, st.deleted, st.failed_deletes
            ));
            1
        }
        Err(reason) => {
            log(format!(
                "清理托盘残影：无感精确清理不可用（{}），回退光标扫描",
                reason
            ));
            fallback()
        }
    }
}

fn idle_secs_f() -> f64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    unsafe {
        let mut li = LASTINPUTINFO {
            cbSize: core::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut li).as_bool() {
            GetTickCount().wrapping_sub(li.dwTime) as f64 / 1000.0
        } else {
            0.0
        }
    }
}

fn window_rect(h: windows::Win32::Foundation::HWND) -> Option<windows::Win32::Foundation::RECT> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut r = windows::Win32::Foundation::RECT::default();
    unsafe { GetWindowRect(h, &mut r).ok()? };
    if r.right <= r.left || r.bottom <= r.top {
        None
    } else {
        Some(r)
    }
}

/// 通知区图标行的水平范围（不含时钟/输入法/显示桌面）。取不到返回 None。
/// Win10：Shell_TrayWnd > TrayNotifyWnd > { SysPager>[ToolbarWindow32], TrayClockWClass, ... }
fn icon_strip() -> Option<(i32, i32, i32)> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, FindWindowW};
    let cls = |s: &str| to_wide(s);
    let (c_tray, c_notify) = (cls("Shell_TrayWnd"), cls("TrayNotifyWnd"));
    unsafe {
        let tray = FindWindowW(PCWSTR::from_raw(c_tray.as_ptr()), PCWSTR::null()).ok()?;
        let notify = FindWindowExW(
            Some(tray),
            None,
            PCWSTR::from_raw(c_notify.as_ptr()),
            PCWSTR::null(),
        )
        .ok()?;
        let (c_pager, c_bar) = (cls("SysPager"), cls("ToolbarWindow32"));
        let rp = window_rect(
            FindWindowExW(
                Some(notify),
                None,
                PCWSTR::from_raw(c_pager.as_ptr()),
                PCWSTR::null(),
            )
            .ok()
            .filter(|h| window_rect(*h).is_some())
            .or_else(|| {
                FindWindowExW(
                    Some(notify),
                    None,
                    PCWSTR::from_raw(c_bar.as_ptr()),
                    PCWSTR::null(),
                )
                .ok()
            })?,
        )?;
        let (c_input, c_clock) = (cls("TrayInputIndicatorWClass"), cls("TrayClockWClass"));
        let right_hwnd = FindWindowExW(
            Some(notify),
            None,
            PCWSTR::from_raw(c_input.as_ptr()),
            PCWSTR::null(),
        )
        .ok()
        .filter(|h| window_rect(*h).is_some())
        .or_else(|| {
            FindWindowExW(
                Some(notify),
                None,
                PCWSTR::from_raw(c_clock.as_ptr()),
                PCWSTR::null(),
            )
            .ok()
        })?;
        let rr = window_rect(right_hwnd)?;
        let left = rp.left + 2;
        let right = rr.left - 4;
        if right - left < 8 {
            return None;
        }
        Some((left, (rp.top + rp.bottom) / 2, right))
    }
}

/// 取消挂起中的会话后残影扫描（新游戏会话开始时调用）。
pub fn cancel_session_nudge() {
    SESSION_NUDGE_GEN.fetch_add(1, Ordering::SeqCst);
}

fn session_gen_alive(gen: u64) -> bool {
    SESSION_NUDGE_GEN.load(Ordering::SeqCst) == gen
}

/// 在托盘图标行上快扫一遍指针，让 explorer 丢掉死进程留下的图标。返回扫过的点数（0 = 没动手）。
pub fn nudge<F: Fn(String)>(log: F) -> usize {
    nudge_with_guard(log, || true)
}

fn nudge_with_guard<F: Fn(String), G: Fn() -> bool>(log: F, alive: G) -> usize {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
    if !alive() {
        log("清理托盘残影：会话状态已变化，取消扫描".into());
        return 0;
    }
    if idle_secs_f() < NUDGE_IDLE_BEFORE {
        log("清理托盘残影：用户正在操作，跳过".into());
        return 0;
    }
    let Some((x0, y, x1)) = icon_strip() else {
        log("清理托盘残影：取不到图标行矩形，跳过".into());
        return 0;
    };
    let mut cur = POINT::default();
    unsafe {
        if GetCursorPos(&mut cur).is_err() {
            return 0;
        }
    }
    let mut pts: Vec<i32> = Vec::new();
    let mut x = x0;
    while x <= x1 && pts.len() < NUDGE_MAX_POINTS {
        pts.push(x);
        x += NUDGE_STEP_PX;
    }
    if pts.is_empty() {
        return 0;
    }
    for px in &pts {
        if !alive() {
            unsafe {
                let _ = SetCursorPos(cur.x, cur.y);
            }
            log("清理托盘残影：扫描中途会话状态变化，提前终止".into());
            return 0;
        }
        unsafe {
            let _ = SetCursorPos(*px, y);
        }
        std::thread::sleep(std::time::Duration::from_millis(NUDGE_STEP_SLEEP_MS));
    }
    unsafe {
        let _ = SetCursorPos(cur.x, cur.y);
    }
    log(format!(
        "清理托盘残影：扫过 {} 点（图标行 {}~{}）",
        pts.len(),
        x0,
        x1
    ));
    pts.len()
}

/// 守护启动后用：起短线程延迟 0.4s 再扫（等被替换进程的图标先「死」透）。
/// C22/DEF-002：冷启时用户往往还在登录/操作（空闲不足 1.2s），首扫会被跳过；
/// 最多再延迟重试 3 次，避免托盘残影永久残留。
/// 方案 A：优先经典通知区无感精确清理，失败才回退光标扫描。
pub fn nudge_async_startup<F: Fn(String) + Send + 'static>(log: F) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        run_startup_nudge(
            || {
                cleanup_tray_once(
                    &log,
                    || scan_classic_tray_icons(true),
                    || nudge(|msg| log(msg)),
                )
            },
            |ms| std::thread::sleep(std::time::Duration::from_millis(ms)),
        );
    });
}

fn run_startup_nudge<G: FnMut() -> usize>(mut attempt: G, mut wait: impl FnMut(u64)) -> usize {
    let mut last = 0;
    for i in 0..=NUDGE_STARTUP_RETRIES {
        last = attempt();
        if last > 0 {
            return last;
        }
        if i < NUDGE_STARTUP_RETRIES {
            wait(NUDGE_RETRY_DELAY_MS);
        }
    }
    last
}

/// 游戏会话结束回到 Idle 后延迟异步扫描托盘残影（方案 A）。
/// 首次延迟 2s 避开联动插件收尾窗口；遇用户正在操作（空闲 < 1.2s）按 2s/5s/10s 追加重试。
/// 等待或扫描过程中若代际变化（新会话开始/再次触发会话结束），立即放弃，不在游戏中动鼠标。
/// 优先经典通知区无感精确清理，失败才回退带空闲/代际保护的光标扫描。
pub fn nudge_async_after_session<F: Fn(String) + Send + 'static>(log: F) {
    let gen = SESSION_NUDGE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        run_after_session_nudge(
            || session_gen_alive(gen),
            || {
                cleanup_tray_once(
                    &log,
                    || scan_classic_tray_icons(true),
                    || nudge_with_guard(|msg| log(msg), || session_gen_alive(gen)),
                )
            },
            |ms| std::thread::sleep(std::time::Duration::from_millis(ms)),
        );
    });
}

fn run_after_session_nudge<A, B, W>(alive: A, mut attempt: B, mut wait: W) -> usize
where
    A: Fn() -> bool,
    B: FnMut() -> usize,
    W: FnMut(u64),
{
    let mut last = 0;
    for delay in AFTER_SESSION_DELAYS_MS {
        wait(delay);
        if !alive() {
            return 0;
        }
        last = attempt();
        if last > 0 {
            return last;
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame16_exists_and_is_16px() {
        let data = frame_bytes(ICON_TEST, FRAME_PX).expect("16 帧");
        let (rgba, w, h) = decode_frame(data, FRAME_PX).expect("解码");
        assert_eq!((w, h), (16, 16));
        assert_eq!(rgba.len(), 16 * 16 * 4);
    }

    /// 16 帧是纯字形透明底，v0.7.9 起字形是 Rust 橙（R 高、G/B 低）
    #[test]
    fn frame16_glyph_is_rust_orange() {
        let (buf, _, _) = decode_frame(frame_bytes(ICON_TEST, 16).unwrap(), 16).unwrap();
        let idx = ((16 * 8 + 8) * 4) as usize;
        let c = (buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]);
        assert!(c.3 > 128, "16 帧中心应不透明: {:?}", c);
        assert!(c.0 > 150 && c.1 < 120 && c.2 < 110, "16 帧字形应是 Rust 橙: {:?}", c);
        assert_eq!(buf[3], 0, "16 帧左上角必须透明（纯字形帧）");
    }

    /// 32 帧是「橙底板 + 白 W」：左上角不透明且呈橙，中心亮（W）
    #[test]
    fn frame32_plate_is_orange_with_white_w() {
        let (buf, _, _) = decode_frame(frame_bytes(ICON_TEST, 32).unwrap(), 32).unwrap();
        // 圆角处透明，取顶边中点作为底板色
        let corner = {
            let idx = ((32 * 2 + 16) * 4) as usize;
            (buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3])
        };
        let center = {
            let idx = ((32 * 16 + 16) * 4) as usize;
            (buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3])
        };
        assert!(corner.3 > 200 && corner.0 > 150 && corner.1 < 120, "32 帧底板应是橙: {:?}", corner);
        assert!(center.0 > 200 && center.1 > 200 && center.2 > 200, "32 帧中心应是白 W: {:?}", center);
    }

    #[test]
    fn exact_frame_wins_over_large() {        // 9 帧 ico：16 帧必须被精确取到，而不是 256 大帧
        let d = frame_bytes(ICON_TEST, 16).unwrap();
        let big = frame_bytes(ICON_TEST, 256).unwrap();
        assert!(d.len() < big.len(), "16 帧 {}B 应小于 256 帧 {}B", d.len(), big.len());
    }

    #[test]
    fn icon_style_red_black_selects_distinct_ico_sets() {
        assert_eq!(IconStyle::parse("black"), IconStyle::Black);
        assert_eq!(IconStyle::parse("blue"), IconStyle::Red);
        let red = icon_rgba(IconStyle::Red, 16).unwrap().0;
        let black = icon_rgba(IconStyle::Black, 16).unwrap().0;
        assert_ne!(red, black, "red 与 black 必须是两套不同图标");
        assert_eq!(red, decode_frame(frame_bytes(ICON_TEST, 16).unwrap(), 16).unwrap().0);
        assert_eq!(black, decode_frame(frame_bytes(ICON_LIGHT, 16).unwrap(), 16).unwrap().0);
    }

    #[test]
    fn menu_has_open_settings_and_quit() {
        use tray_icon::menu::MenuItemKind;
        let menu = build_menu().expect("托盘菜单");
        let got: Vec<(String, String)> = menu
            .items()
            .into_iter()
            .filter_map(|k| match k {
                MenuItemKind::MenuItem(i) => Some((i.id().as_ref().to_string(), i.text())),
                _ => None,
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("open".to_string(), "打开设置".to_string()),
                ("quit".to_string(), "退出".to_string())
            ]
        );
    }

    #[test]
    fn startup_nudge_retries_then_succeeds() {
        let mut calls = 0;
        let mut waits = Vec::new();
        let n = run_startup_nudge(
            || {
                calls += 1;
                if calls < 3 { 0 } else { 7 }
            },
            |ms| waits.push(ms),
        );
        assert_eq!(n, 7);
        assert_eq!(calls, 3, "首扫 + 两次重试后应成功");
        assert_eq!(waits, vec![NUDGE_RETRY_DELAY_MS, NUDGE_RETRY_DELAY_MS]);
    }

    #[test]
    fn startup_nudge_gives_up_after_three_retries() {
        let mut calls = 0;
        let mut waits = 0;
        let n = run_startup_nudge(
            || {
                calls += 1;
                0
            },
            |_| waits += 1,
        );
        assert_eq!(n, 0);
        assert_eq!(calls, 4, "首扫 + 最多 3 次重试");
        assert_eq!(waits, 3);
    }

    #[test]
    fn after_session_nudge_cancelled_during_wait_makes_no_attempt() {
        let mut waits = Vec::new();
        let attempts = std::cell::Cell::new(0);
        let n = run_after_session_nudge(
            || false,
            || {
                attempts.set(attempts.get() + 1);
                40
            },
            |ms| waits.push(ms),
        );
        assert_eq!(n, 0);
        assert_eq!(attempts.get(), 0, "取消后绝不能移动鼠标");
        assert_eq!(waits, vec![2000]);
    }

    #[test]
    fn after_session_nudge_retries_then_succeeds() {
        let mut waits = Vec::new();
        let mut results = [0usize, 0, 40].into_iter();
        let n = run_after_session_nudge(
            || true,
            || results.next().unwrap_or(0),
            |ms| waits.push(ms),
        );
        assert_eq!(n, 40);
        assert_eq!(waits, vec![2000, 2000, 5000]);
    }

    #[test]
    fn after_session_nudge_gives_up_after_max_attempts() {
        let mut waits = Vec::new();
        let mut tries = 0usize;
        let n = run_after_session_nudge(
            || true,
            || {
                tries += 1;
                0
            },
            |ms| waits.push(ms),
        );
        assert_eq!(n, 0);
        assert_eq!(tries, 4);
        assert_eq!(waits, vec![2000, 2000, 5000, 10000]);
    }

    #[test]
    fn cancel_session_nudge_invalidates_captured_generation() {
        let gen = SESSION_NUDGE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(session_gen_alive(gen));
        cancel_session_nudge();
        assert!(!session_gen_alive(gen));
    }

    #[test]
    fn parse_tbbutton_dwdata_reads_x64_offset() {
        let mut raw = [0u8; TBBUTTON_X64_SIZE];
        raw[TBBUTTON_DWDATA_OFFSET..TBBUTTON_DWDATA_OFFSET + 8]
            .copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(parse_tbbutton_dwdata(&raw), Some(0x1122_3344_5566_7788));
        assert_eq!(parse_tbbutton_dwdata(&raw[..TBBUTTON_X64_SIZE - 1]), None);
    }

    #[test]
    fn parse_traydata_identity_reads_hwnd_and_uid() {
        let mut raw = [0u8; TRAYDATA_READ_SIZE];
        raw[0..8].copy_from_slice(&0x0000_0000_001F_0450u64.to_le_bytes());
        raw[TRAYDATA_UID_OFFSET..TRAYDATA_UID_OFFSET + 4].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(parse_traydata_identity(&raw), Some((0x1F_0450, 2)));
        assert_eq!(parse_traydata_identity(&raw[..TRAYDATA_READ_SIZE - 1]), None);
    }

    #[test]
    fn cleanup_once_prefers_classic_prune_without_nudge() {
        use std::cell::{Cell, RefCell};
        let logs: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let nudged = Cell::new(false);
        let n = cleanup_tray_once(
            &|msg: String| logs.borrow_mut().push(msg),
            || {
                Ok(PruneStats {
                    toolbars: 3,
                    buttons: 10,
                    live: 10,
                    ..Default::default()
                })
            },
            || {
                nudged.set(true);
                40
            },
        );
        assert_eq!(n, 1, "精确清理成功应以非零值终止重试");
        assert!(!nudged.get(), "精确清理成功后绝不能再移动光标");
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("无感精确清理完成"), "{}", joined);
    }

    #[test]
    fn cleanup_once_falls_back_to_nudge_when_no_classic_toolbar() {
        use std::cell::{Cell, RefCell};
        let logs: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let nudged = Cell::new(false);
        let n = cleanup_tray_once(
            &|msg: String| logs.borrow_mut().push(msg),
            || Err("未找到经典通知区 ToolbarWindow32（非经典任务栏）".into()),
            || {
                nudged.set(true);
                40
            },
        );
        assert_eq!(n, 40);
        assert!(nudged.get(), "找不到经典工具栏必须回退 nudge");
        let joined = logs.borrow().join("\n");
        assert!(joined.contains("回退光标扫描"), "{}", joined);
    }

    #[test]
    fn cleanup_once_falls_back_to_nudge_on_cross_process_failure() {
        use std::cell::Cell;
        let nudged = Cell::new(false);
        let n = cleanup_tray_once(
            &|_msg: String| {},
            || Err("OpenProcess 失败（pid=5872）".into()),
            || {
                nudged.set(true);
                1
            },
        );
        assert_eq!(n, 1);
        assert!(nudged.get(), "跨进程读取失败必须回退 nudge");
    }

    struct MockBar {
        entries: std::cell::RefCell<Vec<TrayEntry>>,
        read_calls: std::cell::Cell<usize>,
        fail_out_of_range_once_at: Option<usize>,
        fail_getbutton_all: bool,
        delete_result: bool,
        delete_calls: std::cell::Cell<usize>,
    }

    impl MockBar {
        fn new(entries: Vec<TrayEntry>) -> Self {
            MockBar {
                entries: std::cell::RefCell::new(entries),
                read_calls: std::cell::Cell::new(0),
                fail_out_of_range_once_at: None,
                fail_getbutton_all: false,
                delete_result: true,
                delete_calls: std::cell::Cell::new(0),
            }
        }
    }

    impl TrayBarOps for MockBar {
        fn button_count(&self) -> Result<usize, String> {
            Ok(self.entries.borrow().len())
        }

        fn read_entry(&self, index: usize) -> Result<EntryRead, String> {
            let call = self.read_calls.get() + 1;
            self.read_calls.set(call);
            if self.fail_getbutton_all || self.fail_out_of_range_once_at == Some(call) {
                return Ok(EntryRead::OutOfRange);
            }
            let entries = self.entries.borrow();
            match entries.get(index) {
                Some(e) => Ok(EntryRead::Read(*e)),
                // 真实工具栏越界时 TB_GETBUTTON 返回 0，由外层以最新 count 重开一轮
                None => Ok(EntryRead::OutOfRange),
            }
        }

        fn delete_dead(&self, hwnd: u64, uid: u32) -> bool {
            self.delete_calls.set(self.delete_calls.get() + 1);
            if !self.delete_result {
                return false;
            }
            let mut entries = self.entries.borrow_mut();
            match entries.iter().position(|e| e.hwnd == hwnd && e.uid == uid) {
                Some(pos) => {
                    entries.remove(pos);
                    true
                }
                None => false,
            }
        }
    }

    fn live_entry(i: u64) -> TrayEntry {
        TrayEntry {
            hwnd: 0x1000 + i,
            uid: i as u32,
            alive: true,
        }
    }

    fn dead_entry(i: u64) -> TrayEntry {
        TrayEntry {
            hwnd: 0x2000 + i,
            uid: i as u32,
            alive: false,
        }
    }

    #[test]
    fn scan_bar_passes_survives_count_shrink_after_delete() {
        // 10 存活 + 2 失效（分别放在头部与尾部），删除导致按钮总数 12→10，逆序遍历不得越界
        let mut entries: Vec<TrayEntry> = Vec::new();
        entries.push(dead_entry(1));
        for i in 0..10 {
            entries.push(live_entry(i));
        }
        entries.push(dead_entry(2));
        let bar = MockBar::new(entries);
        let st = scan_bar_passes(&bar, true).expect("删除缩容后必须稳定完成，不得报错");
        assert_eq!(st.deleted, 2);
        assert_eq!(st.dead, 0);
        assert_eq!(st.live, 10);
        assert_eq!(st.buttons, 10);
        assert_eq!(st.failed_deletes, 0);
        assert_eq!(bar.entries.borrow().len(), 10);
        assert_eq!(bar.delete_calls.get(), 2);
    }

    #[test]
    fn scan_bar_passes_retries_once_on_getbutton_out_of_range() {
        let mut entries: Vec<TrayEntry> = (0..4).map(live_entry).collect();
        entries.push(dead_entry(9));
        let mut bar = MockBar::new(entries);
        // 第一轮第 2 次读取模拟 Explorer 异步移除导致 TB_GETBUTTON 返回 0
        bar.fail_out_of_range_once_at = Some(2);
        let st = scan_bar_passes(&bar, true).expect("单次 TB_GETBUTTON 失败应重开一轮并成功");
        assert_eq!(st.deleted, 1);
        assert_eq!(st.dead, 0);
        assert_eq!(st.live, 4);
        assert_eq!(bar.entries.borrow().len(), 4);
    }

    #[test]
    fn scan_bar_passes_errors_after_persistent_getbutton_failures() {
        let bar = MockBar::new(vec![live_entry(1), live_entry(2)]);
        let mut bar = bar;
        bar.fail_getbutton_all = true;
        let err = scan_bar_passes(&bar, true).expect_err("连续多轮读取失败必须报错回退");
        assert!(err.contains("TB_GETBUTTON"), "{}", err);
        assert_eq!(bar.read_calls.get(), SCAN_PASS_MAX);
    }

    #[test]
    fn scan_bar_passes_falls_back_when_nim_delete_fails() {
        let mut bar = MockBar::new(vec![live_entry(1), dead_entry(2)]);
        bar.delete_result = false;
        let err = scan_bar_passes(&bar, true).expect_err("NIM_DELETE 返回 FALSE 必须回退 nudge");
        assert!(err.contains("NIM_DELETE"), "{}", err);
        assert_eq!(bar.entries.borrow().len(), 2, "删除失败时不得假装移除");
    }

    #[test]
    fn scan_bar_passes_readonly_never_deletes() {
        let bar = MockBar::new(vec![live_entry(1), live_entry(2), dead_entry(3)]);
        let st = scan_bar_passes(&bar, false).expect("只读校验应成功");
        assert_eq!(st.buttons, 3);
        assert_eq!(st.live, 2);
        assert_eq!(st.dead, 1);
        assert_eq!(st.deleted, 0);
        assert_eq!(bar.delete_calls.get(), 0, "只读模式绝不能调用删除");
    }

    #[test]
    fn cleanup_once_falls_back_when_delete_failed() {
        use std::cell::Cell;
        let nudged = Cell::new(false);
        let n = cleanup_tray_once(
            &|_msg: String| {},
            || Err("Shell_NotifyIconW(NIM_DELETE) 删除失效图标失败 1 个".into()),
            || {
                nudged.set(true);
                40
            },
        );
        assert_eq!(n, 40);
        assert!(nudged.get(), "NIM_DELETE 失败必须回退 nudge");
    }

    /// 本机 Win10 经典任务栏只读校验：delete_dead=false 不调用 NIM_DELETE；
    /// 读取到的 TBBUTTON/TRAYDATA 必须能识别出存活图标（偏移错误会把所有句柄判成失效）。
    #[test]
    #[ignore = "需要本机交互式 explorer 经典任务栏；手动运行 cargo test -- --ignored classic_tray_live_scan"]
    fn classic_tray_live_scan_reads_valid_hwnds_without_deleting() {
        match scan_classic_tray_icons(false) {
            Ok(st) => {
                eprintln!("经典通知区只读校验结果：{:?}", st);
                assert_eq!(st.deleted, 0, "只读模式绝不能删除");
                assert_eq!(st.failed_deletes, 0);
                assert_eq!(st.live + st.dead + st.zero_hwnd, st.buttons);
                assert!(st.toolbars >= 1);
                if st.buttons > 0 {
                    assert!(st.live > 0, "偏移错误：没有任何条目被识别为存活图标 {:?}", st);
                }
            }
            Err(e) => eprintln!("跳过本机经典通知区只读校验：{}", e),
        }
    }

    static PUMP_GOT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    unsafe extern "system" fn pump_test_proc(
        hwnd: windows::Win32::Foundation::HWND,
        msg: u32,
        wparam: windows::Win32::Foundation::WPARAM,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        if msg == windows::Win32::UI::WindowsAndMessaging::WM_APP + 1 {
            PUMP_GOT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return windows::Win32::Foundation::LRESULT(0);
        }
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    #[test]
    fn pump_messages_dispatches_tray_thread_messages() {
        use std::sync::atomic::Ordering;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{HINSTANCE, WPARAM, LPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, PostMessageW, RegisterClassW, UnregisterClassW,
            WNDCLASSW, WM_APP, WINDOW_EX_STYLE, WS_OVERLAPPED,
        };
        let hmod = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let hinst = HINSTANCE(hmod.0);
        let class = to_wide(&format!("wbox_tray_pump_test_{}", std::process::id()));
        let title = to_wide("wbox_tray_pump_test");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(pump_test_proc),
            lpszClassName: PCWSTR::from_raw(class.as_ptr()),
            hInstance: hinst,
            ..Default::default()
        };
        assert_ne!(unsafe { RegisterClassW(&wc) }, 0, "RegisterClassW");
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR::from_raw(class.as_ptr()),
                PCWSTR::from_raw(title.as_ptr()),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst),
                None,
            )
        }
        .expect("CreateWindowExW");
        PUMP_GOT.store(0, Ordering::SeqCst);
        unsafe {
            PostMessageW(Some(hwnd), WM_APP + 1, WPARAM(0), LPARAM(0)).expect("PostMessageW");
        }
        let n = pump_messages();
        assert!(
            PUMP_GOT.load(Ordering::SeqCst) >= 1,
            "pump_messages 未派发窗口消息（本轮处理 {} 条）",
            n
        );
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PCWSTR::from_raw(class.as_ptr()), Some(hinst));
        }
    }
}
