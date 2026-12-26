//! 窗口 / GDI / 菜单 / 消息循环平台封装（P0-5）。
//! desktop_hud 与 shutdown_bin 只通过本模块操作窗口与绘制，插件源码不直接引用 windows crate。

use std::ffi::c_void;

pub type Hwnd = isize;
pub type Hdc = isize;
pub type GdiObj = isize;
pub type Color = u32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

fn hwnd(h: Hwnd) -> windows::Win32::Foundation::HWND {
    windows::Win32::Foundation::HWND(h as *mut c_void)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_win_rect(r: windows::Win32::Foundation::RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

// ---------------- 常量（以原始数值暴露给插件，避免插件依赖 windows 类型） ----------------

pub const WM_ERASEBKGND: u32 = windows::Win32::UI::WindowsAndMessaging::WM_ERASEBKGND;
pub const WM_PAINT: u32 = windows::Win32::UI::WindowsAndMessaging::WM_PAINT;
pub const WM_TIMER: u32 = windows::Win32::UI::WindowsAndMessaging::WM_TIMER;
pub const WM_NCHITTEST: u32 = windows::Win32::UI::WindowsAndMessaging::WM_NCHITTEST;
pub const WM_EXITSIZEMOVE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_EXITSIZEMOVE;
pub const WM_NCRBUTTONUP: u32 = windows::Win32::UI::WindowsAndMessaging::WM_NCRBUTTONUP;
pub const WM_CONTEXTMENU: u32 = windows::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU;
pub const WM_COMMAND: u32 = windows::Win32::UI::WindowsAndMessaging::WM_COMMAND;
pub const WM_CLOSE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_CLOSE;
pub const WM_DESTROY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_DESTROY;
pub const WM_QUERYENDSESSION: u32 = windows::Win32::UI::WindowsAndMessaging::WM_QUERYENDSESSION;
pub const WM_ENDSESSION: u32 = windows::Win32::UI::WindowsAndMessaging::WM_ENDSESSION;
pub const ENDSESSION_LOGOFF: u32 = windows::Win32::UI::WindowsAndMessaging::ENDSESSION_LOGOFF;
pub const HTCAPTION: isize = windows::Win32::UI::WindowsAndMessaging::HTCAPTION as isize;

pub const WS_CHILD: u32 = windows::Win32::UI::WindowsAndMessaging::WS_CHILD.0;
pub const WS_POPUP: u32 = windows::Win32::UI::WindowsAndMessaging::WS_POPUP.0;
pub const WS_EX_LAYERED: u32 = windows::Win32::UI::WindowsAndMessaging::WS_EX_LAYERED.0;
pub const WS_EX_TOOLWINDOW: u32 = windows::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW.0;
pub const WS_EX_TOPMOST: u32 = windows::Win32::UI::WindowsAndMessaging::WS_EX_TOPMOST.0;
pub const WS_EX_TRANSPARENT: u32 = windows::Win32::UI::WindowsAndMessaging::WS_EX_TRANSPARENT.0;

pub const SWP_NOACTIVATE: u32 = windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE.0;
pub const SWP_FRAMECHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED.0;
pub const SWP_SHOWWINDOW: u32 = windows::Win32::UI::WindowsAndMessaging::SWP_SHOWWINDOW.0;

pub const INSERT_TOPMOST: isize = -1;
pub const INSERT_BOTTOM: isize = -2;

pub type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

// ---------------- 窗口类 / 窗口生命周期 ----------------

pub struct WindowClass {
    name: String,
    hinstance: isize,
}

impl WindowClass {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn unregister(&self) {
        if self.hinstance == 0 {
            return;
        }
        let n = wide(&self.name);
        let hinst = windows::Win32::Foundation::HMODULE(self.hinstance as *mut c_void);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::UnregisterClassW(
                windows::core::PCWSTR::from_raw(n.as_ptr()),
                Some(hinst.into()),
            );
        }
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// 注册带唯一类名的窗口类（热重载旧模块仍占类名时自动递增重试）。
pub fn register_class_with_retry(prefix: &str, wndproc: WndProc) -> Result<WindowClass, String> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{RegisterClassW, WNDCLASSW};
    let hinst = unsafe { GetModuleHandleW(None) }
        .map_err(|e| format!("GetModuleHandleW 失败: {}", e))?;
    let raw_proc: unsafe extern "system" fn(
        windows::Win32::Foundation::HWND,
        u32,
        windows::Win32::Foundation::WPARAM,
        windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT = unsafe { std::mem::transmute(wndproc) };
    for _ in 0..4096 {
        let seq = WINDOW_CLASS_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let name = format!("{}_{}_{}", prefix, std::process::id(), seq);
        let w = wide(&name);
        let mut wc = WNDCLASSW::default();
        wc.lpfnWndProc = Some(raw_proc);
        wc.hInstance = hinst.into();
        wc.lpszClassName = windows::core::PCWSTR::from_raw(w.as_ptr());
        if unsafe { RegisterClassW(&wc) } != 0 {
            return Ok(WindowClass {
                name,
                hinstance: hinst.0 as isize,
            });
        }
    }
    Err("RegisterClassW 连续重试仍失败".into())
}

static WINDOW_CLASS_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

pub fn create_window(
    class: &WindowClass,
    title: &str,
    ex_style: u32,
    style: u32,
    parent: Option<Hwnd>,
    w: i32,
    h: i32,
) -> Result<Hwnd, String> {
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WINDOW_EX_STYLE, WINDOW_STYLE};
    let cls_w = wide(&class.name);
    let title_w = wide(title);
    let hinst =
        windows::Win32::Foundation::HMODULE(class.hinstance as *mut c_void);
    let parent_h = parent.map(hwnd);
    let res = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            windows::core::PCWSTR::from_raw(cls_w.as_ptr()),
            windows::core::PCWSTR::from_raw(title_w.as_ptr()),
            WINDOW_STYLE(style),
            0,
            0,
            w,
            h,
            parent_h,
            None,
            Some(hinst.into()),
            None,
        )
    };
    res.map(|h| h.0 as isize)
        .map_err(|e| format!("CreateWindowExW: {}", e))
}

pub fn destroy_window(h: Hwnd) -> bool {
    unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd(h)).is_ok() }
}

pub fn show_window(h: Hwnd, show: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOW};
    unsafe {
        let _ = ShowWindow(hwnd(h), if show { SW_SHOW } else { SW_HIDE });
    }
}

pub fn invalidate_rect(h: Hwnd) {
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd(h)), None, false);
    }
}

pub fn update_window(h: Hwnd) {
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd(h));
    }
}

pub fn post_message(h: Hwnd, msg: u32, wparam: usize, lparam: isize) -> bool {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::PostMessageW(
            Some(hwnd(h)),
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
        )
        .is_ok()
    }
}

pub fn def_window_proc(h: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(
            hwnd(h),
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
        )
        .0
    }
}

pub fn post_quit_message(code: i32) {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(code);
    }
}

pub fn get_parent(h: Hwnd) -> Option<Hwnd> {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetParent(hwnd(h))
            .ok()
            .filter(|p| !p.0.is_null())
            .map(|p| p.0 as isize)
    }
}

pub fn set_parent(h: Hwnd, parent: Option<Hwnd>) {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetParent(hwnd(h), parent.map(hwnd));
    }
}

pub fn window_style(h: Hwnd) -> u32 {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd(h),
            windows::Win32::UI::WindowsAndMessaging::GWL_STYLE,
        ) as u32
    }
}

pub fn set_window_style(h: Hwnd, style: u32) {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd(h),
            windows::Win32::UI::WindowsAndMessaging::GWL_STYLE,
            style as isize,
        );
    }
}

pub fn window_ex_style(h: Hwnd) -> u32 {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd(h),
            windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
        ) as u32
    }
}

pub fn set_window_ex_style(h: Hwnd, style: u32) {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd(h),
            windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
            style as isize,
        );
    }
}

pub fn set_window_pos(
    h: Hwnd,
    insert_after: Option<Hwnd>,
    x: i32,
    y: i32,
    w: i32,
    hgt: i32,
    flags: u32,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SET_WINDOW_POS_FLAGS};
    unsafe {
        SetWindowPos(
            hwnd(h),
            insert_after.map(hwnd),
            x,
            y,
            w,
            hgt,
            SET_WINDOW_POS_FLAGS(flags),
        )
        .is_ok()
    }
}

pub fn window_rect(h: Hwnd) -> Option<Rect> {
    let mut r = windows::Win32::Foundation::RECT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd(h), &mut r).ok()? };
    Some(from_win_rect(r))
}

pub fn client_rect(h: Hwnd) -> Option<Rect> {
    let mut r = windows::Win32::Foundation::RECT::default();
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd(h), &mut r).ok()?;
    }
    Some(from_win_rect(r))
}

pub fn screen_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

pub fn set_layered_window_alpha(h: Hwnd, alpha: u8) -> Result<(), String> {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{SetLayeredWindowAttributes, LWA_ALPHA};
    unsafe { SetLayeredWindowAttributes(hwnd(h), COLORREF(0), alpha, LWA_ALPHA) }
        .map_err(|e| e.to_string())
}

pub fn dpi_for_window(h: Hwnd) -> u32 {
    if h == 0 {
        return applied_dpi();
    }
    let d = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd(h)) };
    if d >= 96 {
        d
    } else {
        applied_dpi()
    }
}

pub fn applied_dpi() -> u32 {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    unsafe {
        let sub_w = wide("Control Panel\\Desktop\\WindowMetrics");
        let key_w = wide("AppliedDPI");
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR::from_raw(sub_w.as_ptr()),
            windows::core::PCWSTR::from_raw(key_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut c_void),
            Some(&mut size),
        );
        if rc.is_ok() && val > 0 {
            val
        } else {
            96
        }
    }
}

pub fn set_thread_dpi_awareness() -> isize {
    use windows::Win32::UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    let prev = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    prev.0 as isize
}

pub fn monitor_work_area(h: Hwnd) -> Rect {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    unsafe {
        let mon = MonitorFromWindow(hwnd(h), MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO::default();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            from_win_rect(mi.rcWork)
        } else {
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    }
}

pub fn find_desktop_workerw() -> Option<Hwnd> {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, FindWindowW, SendMessageTimeoutW, SEND_MESSAGE_TIMEOUT_FLAGS,
    };
    unsafe {
        let progman = FindWindowW(windows::core::w!("Progman"), windows::core::PCWSTR::null())
            .ok()?;
        if progman.0.is_null() {
            return None;
        }
        let mut done: usize = 0;
        let _ = SendMessageTimeoutW(
            progman,
            0x052C,
            windows::Win32::Foundation::WPARAM(0),
            LPARAM(0),
            SEND_MESSAGE_TIMEOUT_FLAGS(0),
            1000,
            Some(&mut done as *mut usize),
        );
        struct FindCtx {
            found: HWND,
        }
        unsafe extern "system" fn find_worker_w(
            hwnd: HWND,
            lparam: LPARAM,
        ) -> windows::core::BOOL {
            use windows::Win32::UI::WindowsAndMessaging::FindWindowExW;
            let def_view = FindWindowExW(
                Some(hwnd),
                None,
                windows::core::w!("SHELLDLL_DefView"),
                windows::core::PCWSTR::null(),
            );
            if def_view.is_ok() {
                if let Ok(w) = FindWindowExW(
                    None,
                    Some(hwnd),
                    windows::core::w!("WorkerW"),
                    windows::core::PCWSTR::null(),
                ) {
                    if !w.0.is_null() {
                        (*(lparam.0 as *mut FindCtx)).found = w;
                        return windows::core::BOOL(0);
                    }
                }
            }
            windows::core::BOOL(1)
        }
        let mut ctx = FindCtx {
            found: HWND(std::ptr::null_mut()),
        };
        let _ = EnumWindows(
            Some(find_worker_w),
            LPARAM(&mut ctx as *mut FindCtx as isize),
        );
        if !ctx.found.0.is_null() {
            Some(ctx.found.0 as isize)
        } else {
            Some(progman.0 as isize)
        }
    }
}

// ---------------- 消息循环 ----------------

pub struct WindowMsg {
    raw: windows::Win32::UI::WindowsAndMessaging::MSG,
}

impl WindowMsg {
    pub fn message(&self) -> u32 {
        self.raw.message
    }
    pub fn wparam(&self) -> usize {
        self.raw.wParam.0
    }
    pub fn lparam(&self) -> isize {
        self.raw.lParam.0
    }
}

pub fn get_message() -> Option<WindowMsg> {
    use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG};
    let mut msg = MSG::default();
    let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
    if r.0 <= 0 {
        None
    } else {
        Some(WindowMsg { raw: msg })
    }
}

pub fn dispatch_message(msg: &WindowMsg) {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, TranslateMessage};
    unsafe {
        let _ = TranslateMessage(&msg.raw);
        let _ = DispatchMessageW(&msg.raw);
    }
}

/// 泵出线程消息队列中的待处理消息；跳过关机会话广播（由窗口过程专门处理），
/// 打印/等待窗口期间保持消息循环活着。
pub fn pump_pending_messages_except_session() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, PostQuitMessage, TranslateMessage, MSG, PM_REMOVE,
        WM_ENDSESSION, WM_QUERYENDSESSION, WM_QUIT,
    };
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if msg.message == WM_QUERYENDSESSION || msg.message == WM_ENDSESSION {
                continue;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}

// ---------------- GDI ----------------

pub struct PaintToken {
    ps: windows::Win32::Graphics::Gdi::PAINTSTRUCT,
}

pub fn begin_paint(h: Hwnd) -> Option<(Hdc, PaintToken)> {
    use windows::Win32::Graphics::Gdi::{BeginPaint, PAINTSTRUCT};
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd(h), &mut ps) };
    if hdc.0.is_null() {
        None
    } else {
        Some((hdc.0 as isize, PaintToken { ps }))
    }
}

pub fn end_paint(h: Hwnd, token: PaintToken) {
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd(h), &token.ps);
    }
}

pub fn measure_text_dc(hdc: Hdc, text: &str) -> i32 {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{GetTextExtentPoint32W, HDC};
    let w: Vec<u16> = text.encode_utf16().collect();
    let mut sz = SIZE::default();
    let ok = unsafe { GetTextExtentPoint32W(HDC(hdc as *mut c_void), &w, &mut sz) };
    if ok.as_bool() {
        sz.cx
    } else {
        0
    }
}

pub fn get_dc(h: Hwnd) -> Option<Hdc> {
    use windows::Win32::Graphics::Gdi::GetDC;
    let hdc = unsafe { GetDC(Some(hwnd(h))) };
    if hdc.0.is_null() {
        None
    } else {
        Some(hdc.0 as isize)
    }
}

pub fn release_dc(h: Hwnd, hdc: Hdc) {
    use windows::Win32::Graphics::Gdi::{ReleaseDC, HDC};
    unsafe {
        let _ = ReleaseDC(Some(hwnd(h)), HDC(hdc as *mut c_void));
    }
}

pub fn select_object(hdc: Hdc, obj: GdiObj) -> GdiObj {
    use windows::Win32::Graphics::Gdi::{SelectObject, HDC, HGDIOBJ};
    unsafe { SelectObject(HDC(hdc as *mut c_void), HGDIOBJ(obj as *mut c_void)).0 as isize }
}

pub fn delete_object(obj: GdiObj) {
    use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
    unsafe {
        let _ = DeleteObject(HGDIOBJ(obj as *mut c_void));
    }
}

pub fn make_font(px: i32) -> Option<GdiObj> {
    use windows::Win32::Graphics::Gdi::{
        CreateFontW, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, FF_MODERN,
        FIXED_PITCH, FW_NORMAL, OUT_DEFAULT_PRECIS,
    };
    let name_w = wide("Consolas");
    let h = unsafe {
        CreateFontW(
            -px,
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
            (FIXED_PITCH.0 as u32) | (FF_MODERN.0 as u32),
            windows::core::PCWSTR::from_raw(name_w.as_ptr()),
        )
    };
    if h.0.is_null() {
        None
    } else {
        Some(h.0 as isize)
    }
}

pub fn create_solid_brush(color: Color) -> GdiObj {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::CreateSolidBrush;
    unsafe { CreateSolidBrush(COLORREF(color)).0 as isize }
}

pub fn fill_rect(hdc: Hdc, rect: &Rect, brush: GdiObj) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{FillRect, HBRUSH, HDC};
    let r = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    unsafe {
        let _ = FillRect(
            HDC(hdc as *mut c_void),
            &r,
            HBRUSH(brush as *mut c_void),
        );
    }
}

pub fn set_bk_transparent(hdc: Hdc) {
    use windows::Win32::Graphics::Gdi::{SetBkMode, HDC, TRANSPARENT};
    unsafe {
        let _ = SetBkMode(HDC(hdc as *mut c_void), TRANSPARENT);
    }
}

pub fn set_text_color(hdc: Hdc, color: Color) {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{SetTextColor, HDC};
    unsafe {
        let _ = SetTextColor(HDC(hdc as *mut c_void), COLORREF(color));
    }
}

pub fn text_out(hdc: Hdc, x: i32, y: i32, text: &str) -> bool {
    use windows::Win32::Graphics::Gdi::{TextOutW, HDC};
    let w: Vec<u16> = text.encode_utf16().collect();
    unsafe { TextOutW(HDC(hdc as *mut c_void), x, y, &w).as_bool() }
}

// ---------------- 弹出菜单 ----------------

pub struct Menu {
    raw: isize,
}

impl Menu {
    pub fn popup() -> Option<Menu> {
        use windows::Win32::UI::WindowsAndMessaging::CreatePopupMenu;
        unsafe { CreatePopupMenu().ok().map(|m| Menu { raw: m.0 as isize }) }
    }

    fn as_hmenu(&self) -> windows::Win32::UI::WindowsAndMessaging::HMENU {
        windows::Win32::UI::WindowsAndMessaging::HMENU(self.raw as *mut c_void)
    }

    pub fn append_item(&self, label: &str, id: usize, checked: bool) {
        use windows::Win32::UI::WindowsAndMessaging::{
            AppendMenuW, MF_CHECKED, MF_STRING, MF_UNCHECKED,
        };
        let w = wide(label);
        let mut flags = MF_STRING;
        flags |= if checked { MF_CHECKED } else { MF_UNCHECKED };
        unsafe {
            let _ = AppendMenuW(
                self.as_hmenu(),
                flags,
                id,
                windows::core::PCWSTR::from_raw(w.as_ptr()),
            );
        }
    }

    pub fn append_separator(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_SEPARATOR};
        unsafe {
            let _ = AppendMenuW(
                self.as_hmenu(),
                MF_SEPARATOR,
                0,
                windows::core::PCWSTR::null(),
            );
        }
    }

    pub fn append_submenu(&self, label: &str, mut sub: Menu) {
        use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_POPUP};
        let w = wide(label);
        let sub_raw = sub.raw;
        sub.raw = 0;
        unsafe {
            let _ = AppendMenuW(
                self.as_hmenu(),
                MF_POPUP,
                sub_raw as usize,
                windows::core::PCWSTR::from_raw(w.as_ptr()),
            );
        }
    }

    pub fn track_popup(&self, h: Hwnd, x: i32, y: i32) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, TrackPopupMenu, TPM_RIGHTBUTTON,
        };
        unsafe {
            let _ = SetForegroundWindow(hwnd(h));
            let _ = TrackPopupMenu(
                self.as_hmenu(),
                TPM_RIGHTBUTTON,
                x,
                y,
                Some(0),
                hwnd(h),
                None,
            );
        }
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        if self.raw != 0 {
            use windows::Win32::UI::WindowsAndMessaging::DestroyMenu;
            unsafe {
                let _ = DestroyMenu(self.as_hmenu());
            }
        }
    }
}
