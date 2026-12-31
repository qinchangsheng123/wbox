//! ABI v3：宿主能力回调契约（`HostApi`）。
//!
//! 本文件是纯数据 + trait 契约：零 `windows` 依赖、零 `unsafe`、零平台实现。
//! 插件只看到 `HostHandle = Arc<dyn HostApi>`，所有进程/限速/ACE/GPU/管道配置/
//! Win32 UI/系统调用都经该回调交给宿主 `RealHostApi` 执行，从而在编译器层面
//! 强制插件零链接平台实现。

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// 窗口类句柄（由宿主创建并持有真实 WindowClass；插件只透传给 create_window）。
#[allow(dead_code)]
pub struct WindowClass {
    pub(crate) inner: Box<dyn std::any::Any>,
}

#[allow(dead_code)]
impl WindowClass {
    pub(crate) fn new(inner: Box<dyn std::any::Any>) -> Self {
        WindowClass { inner }
    }
}

/// 消息句柄（宿主封装真实 MSG；插件只透传给 dispatch_message）。
#[allow(dead_code)]
pub struct WindowMsg {
    pub(crate) inner: Box<dyn std::any::Any>,
    message: u32,
    wparam: usize,
    lparam: isize,
}

#[allow(dead_code)]
impl WindowMsg {
    pub(crate) fn new(
        inner: Box<dyn std::any::Any>,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> Self {
        WindowMsg {
            inner,
            message,
            wparam,
            lparam,
        }
    }
    pub fn message(&self) -> u32 {
        self.message
    }
    pub fn wparam(&self) -> usize {
        self.wparam
    }
    pub fn lparam(&self) -> isize {
        self.lparam
    }
}

/// BeginPaint/EndPaint 令牌（宿主封装真实 PAINTSTRUCT）。
#[allow(dead_code)]
pub struct PaintToken {
    pub(crate) inner: Box<dyn std::any::Any>,
}

#[allow(dead_code)]
impl PaintToken {
    pub(crate) fn new(inner: Box<dyn std::any::Any>) -> Self {
        PaintToken { inner }
    }
}

/// 窗口过程：插件侧以安全的 `extern "system" fn` 提供，宿主负责转成 WNDPROC。
pub type WindowProcFn = extern "system" fn(Hwnd, u32, usize, isize) -> isize;

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: Hwnd,
    pub pid: u32,
    pub class: String,
    pub title: String,
}

// ---------------- 窗口消息/样式常量（与 Win32 数值一致，插件不依赖 windows crate） ----------------

pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_NCHITTEST: u32 = 0x0084;
pub const WM_EXITSIZEMOVE: u32 = 0x0232;
pub const WM_NCRBUTTONUP: u32 = 0x00A5;
pub const WM_CONTEXTMENU: u32 = 0x007B;
pub const WM_COMMAND: u32 = 0x0111;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_QUERYENDSESSION: u32 = 0x0011;
pub const WM_ENDSESSION: u32 = 0x0016;
pub const ENDSESSION_LOGOFF: u32 = 0x8000_0000;
pub const HTCAPTION: isize = 2;

pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_EX_LAYERED: u32 = 0x0008_0000;
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WS_EX_TRANSPARENT: u32 = 0x0000_0020;

pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_FRAMECHANGED: u32 = 0x0020;
pub const SWP_SHOWWINDOW: u32 = 0x0040;

pub const INSERT_TOPMOST: isize = -1;
pub const INSERT_BOTTOM: isize = -2;

// ---------------- 面向状态对象的回调 trait ----------------

pub trait HostGpuSampler: Send {
    /// (GPU 占用 %, 显存占用 %, 显存已用字节, 显存总字节)
    fn sample(&mut self) -> (Option<f64>, Option<f64>, Option<u64>, Option<u64>);
    /// 选卡模式（auto/load/luid:<key>）；仅宿主实现消费。
    fn set_select(&mut self, _s: &str) {}
    fn diagnostics(&self) -> String {
        String::new()
    }
}

pub trait HostSingleCounter: Send {
    fn value(&mut self) -> Option<f64>;
}

pub trait HostAdlClock: Send {
    fn mhz(&self) -> Option<f64>;
}

pub trait HostMenu {
    fn append_item(&self, label: &str, id: usize, checked: bool);
    fn append_separator(&self) {}
    fn append_submenu(&self, _label: &str, _sub: Box<dyn HostMenu>) {}
    fn track_popup(&self, hwnd: Hwnd, x: i32, y: i32);
    fn as_any(&self) -> &dyn std::any::Any;
}

pub trait HostComGuard {}

pub trait HostChild: Send {
    fn id(&self) -> u32;
    fn kill(&mut self) -> Result<(), String>;
    fn wait(&mut self) -> Result<Option<i32>, String>;
    fn try_wait(&mut self) -> Result<Option<i32>, String>;
}

struct NullGpuSampler;
impl HostGpuSampler for NullGpuSampler {
    fn sample(&mut self) -> (Option<f64>, Option<f64>, Option<u64>, Option<u64>) {
        (None, None, None, None)
    }
}

struct NullComGuard;
impl HostComGuard for NullComGuard {}

fn check_daemon_ok(reply: Value) -> Result<Value, String> {
    if reply.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("守护命令执行失败")
            .to_string();
        let msg = match reply.get("code").and_then(Value::as_str) {
            Some(code) if !code.is_empty() && !msg.starts_with(code) => {
                format!("{}：{}", code, msg)
            }
            _ => msg,
        };
        return Err(msg);
    }
    Ok(reply)
}

/// 插件宿主能力回调面。所有方法都带安全默认实现（空实现/拒绝），
/// 由宿主 `RealHostApi` 覆盖为真实平台实现；插件单测只需覆盖用到的方法。
pub trait HostApi: Send + Sync {
    // ---------------- daemon ----------------
    fn daemon_request(&self, _pipe_name: &str, _request: &Value) -> Result<Value, String> {
        Err("守护未连接".into())
    }

    fn daemon_config_get(&self, pipe_name: &str) -> Result<Value, String> {
        let reply = self.daemon_request(pipe_name, &serde_json::json!({"cmd": "config_get"}))?;
        check_daemon_ok(reply)
    }

    fn daemon_config_patch(
        &self,
        pipe_name: &str,
        items: &[(Vec<String>, Value)],
    ) -> Result<Value, String> {
        let payload: Vec<Value> = items
            .iter()
            .map(|(path, value)| serde_json::json!({"path": path, "value": value}))
            .collect();
        let reply = self.daemon_request(
            pipe_name,
            &serde_json::json!({"cmd": "config_patch", "items": payload}),
        )?;
        check_daemon_ok(reply)
    }

    // ---------------- gpu ----------------
    fn gpu_sampler(&self) -> Box<dyn HostGpuSampler> {
        Box::new(NullGpuSampler)
    }

    fn single_counter(&self, _path: &str) -> Option<Box<dyn HostSingleCounter>> {
        None
    }

    fn adl_clock_open(&self) -> Option<Box<dyn HostAdlClock>> {
        None
    }

    // ---------------- proc_win ----------------
    fn proc_rows_ppid(&self) -> Vec<(u32, String, u32)> {
        Vec::new()
    }

    fn proc_terminate(&self, _pid: u32) -> bool {
        false
    }

    fn proc_launch(&self, _path: &str, _args: &str) -> Result<u32, String> {
        Err("宿主未提供进程启动能力".into())
    }

    fn proc_created_sec(&self, _pid: u32) -> Option<u64> {
        None
    }

    fn proc_close_windows_of_pids(&self, _pids: &[u32]) -> usize {
        0
    }

    fn proc_process_path(&self, _pid: u32) -> String {
        String::new()
    }

    fn proc_enum_windows_info(&self, _include_untitled: bool) -> Vec<WindowInfo> {
        Vec::new()
    }

    fn proc_close_hwnd(&self, _hwnd: isize) -> bool {
        false
    }

    // ---------------- throttle ----------------
    fn throttle_process(&self, _pid: u32, _io_priority: u32) -> Result<String, String> {
        Err("宿主未提供限速能力".into())
    }

    fn restore_process(&self, _pid: u32) -> bool {
        false
    }

    // ---------------- ace ----------------
    fn ace_services_running_all(&self, _names: &[String]) -> Vec<(String, String)> {
        Vec::new()
    }

    fn ace_stop_service(&self, _name: &str) -> Result<String, String> {
        Err("宿主未提供 ACE 服务控制能力".into())
    }

    // ---------------- win_sys ----------------
    fn atomic_write_bytes(&self, path: &Path, data: &[u8]) -> Result<(), String> {
        crate::win_util::atomic_write_bytes(path, data)
    }

    fn enable_privilege(&self, _name: &str) -> Result<(), String> {
        Err("宿主未提供提权能力".into())
    }

    fn initiate_shutdown(&self, _message: &str, _timeout_secs: u32) -> Result<(), String> {
        Err("宿主未提供关机能力".into())
    }

    fn abort_shutdown(&self) -> Result<(), String> {
        Err("宿主未提供取消关机能力".into())
    }

    fn local_hm(&self) -> (u32, u32) {
        (0, 0)
    }

    fn input_idle_secs(&self) -> Option<u64> {
        None
    }

    fn process_times(&self, _pid: u32) -> Option<(u64, u64)> {
        None
    }

    fn screen_cpu(&self, _prev: &mut (u64, u64, u64)) -> f64 {
        0.0
    }

    fn ram_usage(&self) -> (f64, Option<u64>, Option<u64>) {
        (0.0, None, None)
    }

    fn nominal_cpu_mhz(&self) -> Option<f64> {
        None
    }

    fn nvidia_clock_mhz(&self) -> Option<f64> {
        None
    }

    fn command_hidden_detached(
        &self,
        _program: &str,
        _args: &[String],
    ) -> Result<Box<dyn HostChild>, String> {
        Err("宿主未提供进程启动能力".into())
    }

    fn open_in_notepad(&self, _path: &Path) -> Result<(), String> {
        Err("宿主未提供记事本打开能力".into())
    }

    fn uninstall_display_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn current_user_sid_string(&self) -> Option<String> {
        None
    }

    fn fixed_recycle_dirs_for_sid(&self, _sid: &str) -> Vec<PathBuf> {
        Vec::new()
    }

    fn remove_path_retry(&self, _path: &Path, _is_dir: bool) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "宿主未提供删除能力",
        ))
    }

    fn symlink_file_attributes(&self, _path: &Path) -> Option<u32> {
        None
    }

    fn set_file_attributes_normal(&self, _path: &Path) {}

    fn set_file_readonly(&self, _path: &Path, _readonly: bool) {}

    fn init_com_sta(&self) -> Box<dyn HostComGuard> {
        Box::new(NullComGuard)
    }

    fn query_recycle_bin(&self) -> Option<(i64, i64)> {
        None
    }

    fn empty_recycle_bin(&self) -> u32 {
        0
    }

    fn set_process_shutdown_parameters(&self, _level: u32) {}

    fn shutdown_block_reason_create(&self, _hwnd: Hwnd, _reason: &str) -> bool {
        false
    }

    fn shutdown_block_reason_destroy(&self, _hwnd: Hwnd) {}

    // ---------------- win_ui ----------------
    fn register_class_with_retry(
        &self,
        _prefix: &str,
        _proc: WindowProcFn,
    ) -> Result<WindowClass, String> {
        Err("宿主未提供窗口类注册能力".into())
    }

    fn create_window(
        &self,
        _class: &WindowClass,
        _title: &str,
        _ex_style: u32,
        _style: u32,
        _parent: Option<Hwnd>,
        _w: i32,
        _h: i32,
    ) -> Result<Hwnd, String> {
        Err("宿主未提供创建窗口能力".into())
    }

    fn destroy_window(&self, _h: Hwnd) -> bool {
        false
    }

    fn show_window(&self, _h: Hwnd, _show: bool) {}

    fn invalidate_rect(&self, _h: Hwnd) {}

    fn update_window(&self, _h: Hwnd) {}

    fn post_message(&self, _h: Hwnd, _msg: u32, _wparam: usize, _lparam: isize) -> bool {
        false
    }

    fn def_window_proc(&self, _h: Hwnd, _msg: u32, _wparam: usize, _lparam: isize) -> isize {
        0
    }

    fn post_quit_message(&self, _code: i32) {}

    fn get_parent(&self, _h: Hwnd) -> Option<Hwnd> {
        None
    }

    fn set_parent(&self, _h: Hwnd, _parent: Option<Hwnd>) {}

    fn window_style(&self, _h: Hwnd) -> u32 {
        0
    }

    fn set_window_style(&self, _h: Hwnd, _style: u32) {}

    fn window_ex_style(&self, _h: Hwnd) -> u32 {
        0
    }

    fn set_window_ex_style(&self, _h: Hwnd, _style: u32) {}

    fn set_window_pos(
        &self,
        _h: Hwnd,
        _insert_after: Option<Hwnd>,
        _x: i32,
        _y: i32,
        _w: i32,
        _hgt: i32,
        _flags: u32,
    ) -> bool {
        false
    }

    fn window_rect(&self, _h: Hwnd) -> Option<Rect> {
        None
    }

    fn client_rect(&self, _h: Hwnd) -> Option<Rect> {
        None
    }

    fn screen_size(&self) -> (i32, i32) {
        (0, 0)
    }

    fn set_layered_window_alpha(&self, _h: Hwnd, _alpha: u8) -> Result<(), String> {
        Err("宿主未提供分层窗口能力".into())
    }

    fn dpi_for_window(&self, _h: Hwnd) -> u32 {
        96
    }

    fn set_thread_dpi_awareness(&self) -> isize {
        0
    }

    fn monitor_work_area(&self, _h: Hwnd) -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    }

    fn find_desktop_workerw(&self) -> Option<Hwnd> {
        None
    }

    fn get_message(&self) -> Option<WindowMsg> {
        None
    }

    fn dispatch_message(&self, _msg: &WindowMsg) {}

    fn pump_pending_messages_except_session(&self) {}

    fn begin_paint(&self, _h: Hwnd) -> Option<(Hdc, PaintToken)> {
        None
    }

    fn end_paint(&self, _h: Hwnd, _token: PaintToken) {}

    fn measure_text_dc(&self, _hdc: Hdc, _text: &str) -> i32 {
        0
    }

    fn get_dc(&self, _h: Hwnd) -> Option<Hdc> {
        None
    }

    fn release_dc(&self, _h: Hwnd, _hdc: Hdc) {}

    fn select_object(&self, _hdc: Hdc, _obj: GdiObj) -> GdiObj {
        0
    }

    fn delete_object(&self, _obj: GdiObj) {}

    fn make_font(&self, _px: i32) -> Option<GdiObj> {
        None
    }

    fn create_solid_brush(&self, _color: Color) -> GdiObj {
        0
    }

    fn fill_rect(&self, _hdc: Hdc, _rect: &Rect, _brush: GdiObj) {}

    fn set_bk_transparent(&self, _hdc: Hdc) {}

    fn set_text_color(&self, _hdc: Hdc, _color: Color) {}

    fn text_out(&self, _hdc: Hdc, _x: i32, _y: i32, _text: &str) -> bool {
        false
    }

    fn menu_popup(&self) -> Option<Box<dyn HostMenu>> {
        None
    }
}

pub type HostHandle = Arc<dyn HostApi>;

/// 惰性空宿主：插件对象在 `bind_host` 之前使用；宿主加载器始终注入 `RealHostApi`。
pub struct NullHost;

impl HostApi for NullHost {
    // 显式覆盖 daemon 相关默认实现，避免未绑定时把 serde_json json! 默认体链接进插件 DLL。
    fn daemon_request(&self, _pipe_name: &str, _request: &Value) -> Result<Value, String> {
        Err("守护未连接".into())
    }
    fn daemon_config_get(&self, _pipe_name: &str) -> Result<Value, String> {
        Err("守护未连接".into())
    }
    fn daemon_config_patch(
        &self,
        _pipe_name: &str,
        _items: &[(Vec<String>, Value)],
    ) -> Result<Value, String> {
        Err("守护未连接".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_daemon_ok_preserves_error_code_without_duplicating() {
        let err = check_daemon_ok(serde_json::json!({
            "ok": false,
            "code": "E_DENIED",
            "error": "权限不足"
        }))
        .unwrap_err();
        assert_eq!(err, "E_DENIED：权限不足");

        let err2 = check_daemon_ok(serde_json::json!({
            "ok": false,
            "code": "E_DENIED",
            "error": "E_DENIED：权限不足"
        }))
        .unwrap_err();
        assert_eq!(err2, "E_DENIED：权限不足");
    }
}
