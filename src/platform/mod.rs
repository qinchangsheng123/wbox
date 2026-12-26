//! 平台边界封装（Phase 2A）：面板/入口的 Win32/COM/GDI、文件对话框、单实例激活、
//! 托盘图标适配、日志探测与外部进程调用统一收口到本模块，避免 UI 层直连系统 API。

/// 守护未运行时的“启动守护”物理边界：未运行的守护无法经命名管道处理启动请求，
/// 因此面板只能通过这一个平台入口拉起计划任务（内部复用 guardctl::start_guard）。
pub fn start_guard_when_offline() -> Result<String, String> {
    crate::guardctl::start_guard()
}

/// 系统模态确认框（是/否）。仅用于确认类交互，不执行包内代码。
pub fn confirm_dialog(title: &str, body: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONQUESTION, MB_YESNO,
    };
    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let body_w: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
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
    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let body_w: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(body_w.as_ptr()),
            PCWSTR::from_raw(title_w.as_ptr()),
            MB_OK | MB_ICONWARNING,
        );
    }
}
