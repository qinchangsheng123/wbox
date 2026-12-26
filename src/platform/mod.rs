//! 平台边界封装（Phase 2A）：面板/入口的 Win32/COM/GDI、文件对话框、单实例激活、
//! 托盘图标适配、日志探测与外部进程调用统一收口到本模块，避免 UI 层直连系统 API。

use std::path::{Path, PathBuf};

pub mod state;
pub mod task;

/// 守护可能写入的核心日志文件名（面板只经 platform 探测，不直接拼路径）。
pub const CORE_LOG_FILE: &str = "guard_rs.log";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct StaGuard(bool);
impl StaGuard {
    fn new() -> Self {
        let ok = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            )
            .is_ok()
        };
        StaGuard(ok)
    }
}
impl Drop for StaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

/// 守护未运行时的“启动守护”物理边界：未运行的守护无法经命名管道处理启动请求，
/// 因此面板只能通过这一个平台入口拉起计划任务（内部复用 guardctl::start_guard）。
pub fn start_guard_when_offline() -> Result<String, String> {
    crate::guardctl::start_guard(crate::platform::state::resolve_guard_task())
}

/// 本地时间戳（诊断包文件名，平台封装）。
pub fn local_stamp() -> String {
    unsafe {
        let st = windows::Win32::System::SystemInformation::GetLocalTime();
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
}

/// 系统模态确认框（是/否）。仅用于确认类交互，不执行包内代码。
pub fn confirm_dialog(title: &str, body: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONQUESTION, MB_YESNO,
    };
    let title_w = wide(title);
    let body_w = wide(body);
    let res = unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(body_w.as_ptr()),
            PCWSTR::from_raw(title_w.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        )
    };
    res.0 == IDYES.0
}

/// 系统模态提示框（确定）。
pub fn message_dialog(title: &str, body: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
    let title_w = wide(title);
    let body_w = wide(body);
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(body_w.as_ptr()),
            PCWSTR::from_raw(title_w.as_ptr()),
            MB_OK | MB_ICONWARNING,
        );
    }
}

/// 当前进程是否以管理员令牌运行。
pub fn is_user_admin() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

/// 当前进程模块统计：(总模块数, 插件 cache 目录模块数)。
pub fn plugin_module_budget() -> (usize, usize) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    unsafe {
        let mut snap = None;
        for _ in 0..3 {
            match CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, GetCurrentProcessId()) {
                Ok(h) => {
                    snap = Some(h);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        let snap = match snap {
            Some(h) => h,
            None => return (0, 0),
        };
        let mut total = 0usize;
        let mut plugin = 0usize;
        let mut e = MODULEENTRY32W::default();
        e.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        if Module32FirstW(snap, &mut e).is_ok() {
            loop {
                total += 1;
                let len = e.szExePath.iter().position(|&c| c == 0).unwrap_or(0);
                let path = String::from_utf16_lossy(&e.szExePath[..len]).to_lowercase();
                if path.contains("\\plugins\\cache\\") {
                    plugin += 1;
                }
                if Module32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        (total, plugin)
    }
}

/// 本地时间戳字符串：(文件名戳 yyyyMMdd-HHmmss-mmm, 可读时间 yyyy-MM-dd HH:mm:ss.mmm)。
pub fn local_time_strings() -> (String, String) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let human = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    (stamp, human)
}

/// C14：找到已有的 GUI 主窗口并恢复/前置。启动瞬间第一个 GUI 可能还没建窗，最多等 1 秒。
pub fn activate_existing_gui() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, SetForegroundWindow, ShowWindow, SwitchToThisWindow,
        SW_RESTORE,
    };
    for attempt in 0..20 {
        if let Ok(hwnd) = unsafe { FindWindowW(None, windows::core::w!("WBOX 测试版")) } {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                SwitchToThisWindow(hwnd, true);
            }
            return true;
        }
        if attempt < 19 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    false
}

/// 监听 GUI 单实例激活事件：收到信号后调用 `on_activate`（回调内负责置位与唤醒 UI）。
pub fn spawn_activation_listener(on_activate: impl Fn() + Send + 'static) {
    let Ok(handle) = crate::single::create_gui_activate_event() else {
        return;
    };
    let raw = handle.0 as usize;
    std::thread::spawn(move || {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
        let h = HANDLE(raw as *mut std::ffi::c_void);
        loop {
            let r = unsafe { WaitForSingleObject(h, INFINITE) };
            if r != WAIT_OBJECT_0 {
                break;
            }
            on_activate();
        }
    });
}

/// 从配置路径读取图标风格（托盘/窗口图标共用的适配入口）。
pub fn window_icon_style(cfg_path: &Path) -> crate::tray::IconStyle {
    crate::tray::icon_style(cfg_path)
}

/// 解析配置字符串中的图标风格。
pub fn parse_icon_style(s: &str) -> crate::tray::IconStyle {
    crate::tray::IconStyle::parse(s)
}

/// 取窗口/任务栏图标指定尺寸帧的 RGBA。
pub fn window_icon_rgba(
    style: crate::tray::IconStyle,
    px: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    crate::tray::icon_rgba(style, px)
}

fn own_gui_hwnd() -> Option<windows::Win32::Foundation::HWND> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    };
    struct Ctx {
        pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != ctx.pid {
            return BOOL(1);
        }
        let n = GetWindowTextLengthW(hwnd);
        if n <= 0 || n > 64 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (n + 1) as usize];
        let got = GetWindowTextW(hwnd, &mut buf);
        let title: String = buf[..got.max(0) as usize]
            .iter()
            .map(|c| char::from_u32(*c as u32).unwrap_or(' '))
            .collect();
        if title == "WBOX 测试版" {
            ctx.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        pid: unsafe { windows::Win32::System::Threading::GetCurrentProcessId() },
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.found
}

/// 设置页切图标风格后无需重启：窗口/任务栏图标下一帧热切换。
pub fn sync_window_icon_style(style: crate::tray::IconStyle) {
    use std::sync::atomic::{AtomicU8, Ordering};
    static APPLIED: AtomicU8 = AtomicU8::new(2);
    let code = if style == crate::tray::IconStyle::Black {
        1u8
    } else {
        0u8
    };
    if APPLIED.load(Ordering::SeqCst) == code {
        return;
    }
    if let Some(h) = own_gui_hwnd() {
        if crate::tray::apply_window_icons(h, style) {
            APPLIED.store(code, Ordering::SeqCst);
        }
    }
}

/// 原生 COM 文件选择框：选择 .zip 插件包（内部初始化 COM STA，取消返回 None）。
pub fn pick_plugin_zip() -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST, FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
    };
    let _sta = StaGuard::new();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().unwrap_or_default();
        let _ = dialog.SetOptions(opts | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST);
        let title = wide("选择 WBOX 插件包");
        let _ = dialog.SetTitle(PCWSTR::from_raw(title.as_ptr()));
        let name = wide("WBOX 插件包 (*.zip)");
        let spec = wide("*.zip");
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(name.as_ptr()),
            pszSpec: PCWSTR::from_raw(spec.as_ptr()),
        }];
        let _ = dialog.SetFileTypes(&filters);
        if dialog.Show(None).is_err() {
            return None;
        }
        let item = dialog.GetResult().ok()?;
        let raw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void));
        path_str.map(PathBuf::from)
    }
}

/// 原生文件选择框（.wbpanel / .zip，内部初始化 COM STA，取消返回 None）。
pub fn pick_panel_archive() -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OPENFILENAMEW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
    };
    let _sta = StaGuard::new();
    let filter = wide("面板包 (*.wbpanel;*.zip)\0*.wbpanel;*.zip\0所有文件\0*.*\0");
    let title = wide("安装面板");
    let mut file = [0u16; 2048];
    let mut ofn = OPENFILENAMEW::default();
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = PCWSTR::from_raw(filter.as_ptr());
    ofn.lpstrFile = windows::core::PWSTR::from_raw(file.as_mut_ptr());
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrTitle = PCWSTR::from_raw(title.as_ptr());
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    let ok = unsafe { GetOpenFileNameW(&mut ofn).as_bool() };
    if !ok {
        return None;
    }
    let end = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    let s = String::from_utf16_lossy(&file[..end]);
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// 用系统默认浏览器/关联程序打开 URL。
pub fn open_url(url: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let op = wide("open");
    let u = wide(url);
    let h = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(op.as_ptr()),
            PCWSTR::from_raw(u.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if h.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW={}", h.0 as isize))
    }
}

/// 探测核心日志是否可写（打开 create+append；面板不直接拼日志路径/不直接探测）。
pub fn probe_core_log_writable(app_dir: &Path) -> bool {
    let log_path = app_dir.join(CORE_LOG_FILE);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .is_ok()
}

/// 打开资源管理器并选中指定文件。
pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
    std::process::Command::new("explorer")
        .arg("/select,")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 用资源管理器打开目录。
pub fn open_folder(path: &Path) -> Result<(), String> {
    std::process::Command::new("explorer")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 用记事本打开文本文件。
pub fn edit_text_file(path: &Path) -> Result<(), String> {
    std::process::Command::new("notepad")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 拉起同程序的面板子进程（托盘“打开设置”等入口用）。
pub fn launch_gui_panel() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg("gui")
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_wrapper_returns_requested_frame() {
        let style = parse_icon_style("black");
        let (rgba, w, h) = window_icon_rgba(style, 32).expect("32px 图标帧");
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
    }

    #[test]
    fn local_time_strings_have_expected_shape() {
        let (stamp, human) = local_time_strings();
        assert_eq!(stamp.len(), 19, "stamp={stamp}");
        assert_eq!(human.len(), 23, "human={human}");
        assert!(stamp.contains('-') && human.contains('-'));
    }

    #[test]
    fn probe_core_log_writable_creates_and_detects_missing_dir() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-platform-logprobe-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(probe_core_log_writable(&dir), "可写目录应探测为 true");
        assert!(dir.join(CORE_LOG_FILE).exists(), "探测应创建日志文件");
        assert!(
            !probe_core_log_writable(&dir.join("missing-subdir")),
            "父目录不存在应探测为 false"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
