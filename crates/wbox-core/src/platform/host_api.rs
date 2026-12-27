//! ABI v3 宿主真实平台实现：把 `HostApi` 回调集中转发到 `platform` 各模块。
//! 本文件仅在 `platform` feature 下编译，插件 DLL 不链接本模块。

use super::{daemon, proc_win, throttle, win_sys, win_ui};
use crate::host_api::{
    Color, GdiObj, Hdc, HostAdlClock, HostApi as HostApiTrait, HostChild, HostComGuard,
    HostGpuSampler, HostMenu, HostSingleCounter, Hwnd, PaintToken, Rect, WindowClass, WindowInfo,
    WindowMsg, WindowProcFn,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub struct RealHostApi;

struct RealGpuSampler(#[cfg(feature = "gpu")] super::gpu::GpuSampler);

impl HostGpuSampler for RealGpuSampler {
    fn sample(&mut self) -> (Option<f64>, Option<f64>, Option<u64>, Option<u64>) {
        #[cfg(feature = "gpu")]
        {
            self.0.sample()
        }
        #[cfg(not(feature = "gpu"))]
        {
            (None, None, None, None)
        }
    }
    fn set_select(&mut self, s: &str) {
        #[cfg(feature = "gpu")]
        {
            self.0.set_select(s);
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = s;
        }
    }
    fn diagnostics(&self) -> String {
        #[cfg(feature = "gpu")]
        {
            self.0.diagnostics()
        }
        #[cfg(not(feature = "gpu"))]
        {
            String::new()
        }
    }
}

#[cfg(feature = "gpu")]
struct RealSingleCounter {
    inner: super::gpu::SingleCounter,
}

#[cfg(feature = "gpu")]
impl HostSingleCounter for RealSingleCounter {
    fn value(&mut self) -> Option<f64> {
        self.inner.value()
    }
}

struct RealAdlClock(win_sys::AdlClock);

impl HostAdlClock for RealAdlClock {
    fn mhz(&self) -> Option<f64> {
        self.0.mhz()
    }
}

struct RealMenu(std::sync::Arc<std::sync::Mutex<Option<win_ui::Menu>>>);

fn lock_menu<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl HostMenu for RealMenu {
    fn append_item(&self, label: &str, id: usize, checked: bool) {
        if let Some(m) = lock_menu(&self.0).as_ref() {
            m.append_item(label, id, checked);
        }
    }
    fn track_popup(&self, hwnd: Hwnd, x: i32, y: i32) {
        if let Some(m) = lock_menu(&self.0).as_ref() {
            m.track_popup(hwnd, x, y);
        }
    }
    fn append_separator(&self) {
        if let Some(m) = lock_menu(&self.0).as_ref() {
            m.append_separator();
        }
    }
    fn append_submenu(&self, label: &str, sub: Box<dyn HostMenu>) {
        if let Some(sub) = sub.as_any().downcast_ref::<RealMenu>() {
            let took = lock_menu(&sub.0).take();
            let parent_guard = lock_menu(&self.0);
            if let (Some(sub_m), Some(parent)) = (took, parent_guard.as_ref()) {
                parent.append_submenu(label, sub_m);
            }
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct RealComGuard(#[allow(dead_code)] win_sys::ComStaGuard);
impl HostComGuard for RealComGuard {}

struct RealChild(std::process::Child);

impl HostChild for RealChild {
    fn id(&self) -> u32 {
        self.0.id()
    }
    fn kill(&mut self) -> Result<(), String> {
        self.0.kill().map_err(|e| e.to_string())
    }
    fn wait(&mut self) -> Result<Option<i32>, String> {
        self.0
            .wait()
            .map(|s| Some(s.code().unwrap_or(-1)))
            .map_err(|e| e.to_string())
    }
    fn try_wait(&mut self) -> Result<Option<i32>, String> {
        self.0
            .try_wait()
            .map(|s| s.map(|s| s.code().unwrap_or(-1)))
            .map_err(|e| e.to_string())
    }
}

fn rect_from(r: win_ui::Rect) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn window_info_from(w: proc_win::WindowInfo) -> WindowInfo {
    WindowInfo {
        hwnd: w.hwnd,
        pid: w.pid,
        class: w.class,
        title: w.title,
    }
}

impl HostApiTrait for RealHostApi {
    fn daemon_request(
        &self,
        pipe_name: &str,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        use daemon::DaemonTransport;
        daemon::NamedPipeTransport.request(pipe_name, request)
    }

    fn gpu_sampler(&self) -> Box<dyn HostGpuSampler> {
        #[cfg(feature = "gpu")]
        {
            Box::new(RealGpuSampler(super::gpu::GpuSampler::new()))
        }
        #[cfg(not(feature = "gpu"))]
        {
            Box::new(RealGpuSampler())
        }
    }

    fn single_counter(&self, path: &str) -> Option<Box<dyn HostSingleCounter>> {
        #[cfg(feature = "gpu")]
        {
            super::gpu::SingleCounter::new(path)
                .map(|inner| Box::new(RealSingleCounter { inner }) as Box<dyn HostSingleCounter>)
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = path;
            None
        }
    }

    fn adl_clock_open(&self) -> Option<Box<dyn HostAdlClock>> {
        win_sys::AdlClock::open().map(|c| Box::new(RealAdlClock(c)) as Box<dyn HostAdlClock>)
    }

    fn proc_rows_ppid(&self) -> Vec<(u32, String, u32)> {
        proc_win::proc_rows_ppid()
    }
    fn proc_terminate(&self, pid: u32) -> bool {
        proc_win::terminate(pid)
    }
    fn proc_launch(&self, path: &str, args: &str) -> Result<u32, String> {
        proc_win::launch(path, args)
    }
    fn proc_created_sec(&self, pid: u32) -> Option<u64> {
        proc_win::created_sec(pid)
    }
    fn proc_close_windows_of_pids(&self, pids: &[u32]) -> usize {
        proc_win::close_windows_of_pids(pids)
    }
    fn proc_process_path(&self, pid: u32) -> String {
        proc_win::process_path(pid)
    }
    fn proc_enum_windows_info(&self, include_untitled: bool) -> Vec<WindowInfo> {
        proc_win::enum_windows_info(include_untitled)
            .into_iter()
            .map(window_info_from)
            .collect()
    }
    fn proc_close_hwnd(&self, hwnd: isize) -> bool {
        proc_win::close_hwnd(hwnd)
    }

    fn throttle_process(&self, pid: u32, io_priority: u32) -> Result<String, String> {
        throttle::throttle_process(pid, io_priority)
    }
    fn restore_process(&self, pid: u32) -> bool {
        throttle::restore_process(pid)
    }

    fn ace_services_running_all(&self, names: &[String]) -> Vec<(String, String)> {
        #[cfg(feature = "ace-service")]
        {
            super::ace::services_running_all(names)
        }
        #[cfg(not(feature = "ace-service"))]
        {
            let _ = names;
            Vec::new()
        }
    }

    fn ace_stop_service(&self, name: &str) -> Result<String, String> {
        #[cfg(feature = "ace-service")]
        {
            super::ace::stop_service(name)
        }
        #[cfg(not(feature = "ace-service"))]
        {
            let _ = name;
            Err("ACE 服务能力未启用".into())
        }
    }

    fn atomic_write_bytes(&self, path: &Path, data: &[u8]) -> Result<(), String> {
        win_sys::atomic_write_bytes(path, data)
    }
    fn enable_privilege(&self, name: &str) -> Result<(), String> {
        win_sys::enable_privilege(name)
    }
    fn initiate_shutdown(&self, message: &str, timeout_secs: u32) -> Result<(), String> {
        win_sys::initiate_shutdown(message, timeout_secs)
    }
    fn abort_shutdown(&self) -> Result<(), String> {
        win_sys::abort_shutdown()
    }
    fn local_hm(&self) -> (u32, u32) {
        win_sys::local_hm()
    }
    fn input_idle_secs(&self) -> Option<u64> {
        win_sys::input_idle_secs()
    }
    fn process_times(&self, pid: u32) -> Option<(u64, u64)> {
        win_sys::process_times(pid)
    }
    fn screen_cpu(&self, prev: &mut (u64, u64, u64)) -> f64 {
        win_sys::screen_cpu(prev)
    }
    fn ram_usage(&self) -> (f64, Option<u64>, Option<u64>) {
        win_sys::ram_usage()
    }
    fn nominal_cpu_mhz(&self) -> Option<f64> {
        win_sys::nominal_cpu_mhz()
    }
    fn nvidia_clock_mhz(&self) -> Option<f64> {
        win_sys::nvidia_clock_mhz()
    }
    fn command_hidden_detached(
        &self,
        program: &str,
        args: &[String],
    ) -> Result<Box<dyn HostChild>, String> {
        win_sys::command_hidden_detached(program, args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|c| Box::new(RealChild(c)) as Box<dyn HostChild>)
            .map_err(|e| e.to_string())
    }
    fn open_in_notepad(&self, path: &Path) -> Result<(), String> {
        win_sys::open_in_notepad(path)
    }
    fn uninstall_display_names(&self) -> Vec<String> {
        win_sys::uninstall_display_names()
    }
    fn current_user_sid_string(&self) -> Option<String> {
        win_sys::current_user_sid_string()
    }
    fn fixed_recycle_dirs_for_sid(&self, sid: &str) -> Vec<PathBuf> {
        win_sys::fixed_recycle_dirs_for_sid(sid)
    }
    fn remove_path_retry(&self, path: &Path, is_dir: bool) -> std::io::Result<()> {
        win_sys::remove_path_retry(path, is_dir)
    }
    fn symlink_file_attributes(&self, path: &Path) -> Option<u32> {
        win_sys::symlink_file_attributes(path)
    }
    fn set_file_attributes_normal(&self, path: &Path) {
        win_sys::set_file_attributes_normal(path);
    }
    fn set_file_readonly(&self, path: &Path, readonly: bool) {
        win_sys::set_file_readonly(path, readonly);
    }
    fn init_com_sta(&self) -> Box<dyn HostComGuard> {
        Box::new(RealComGuard(win_sys::init_com_sta()))
    }
    fn query_recycle_bin(&self) -> Option<(i64, i64)> {
        win_sys::query_recycle_bin()
    }
    fn empty_recycle_bin(&self) -> u32 {
        win_sys::empty_recycle_bin()
    }
    fn set_process_shutdown_parameters(&self, level: u32) {
        win_sys::set_process_shutdown_parameters(level);
    }
    fn shutdown_block_reason_create(&self, hwnd: Hwnd, reason: &str) -> bool {
        win_sys::shutdown_block_reason_create(hwnd, reason)
    }
    fn shutdown_block_reason_destroy(&self, hwnd: Hwnd) {
        win_sys::shutdown_block_reason_destroy(hwnd);
    }

    fn register_class_with_retry(
        &self,
        prefix: &str,
        proc: WindowProcFn,
    ) -> Result<WindowClass, String> {
        // 插件侧使用安全 fn；Win32 WNDPROC 需要 unsafe fn 指针类型，等价 ABI 转换。
        let wndproc: win_ui::WndProc = unsafe { std::mem::transmute(proc) };
        win_ui::register_class_with_retry(prefix, wndproc)
            .map(|c| WindowClass::new(Box::new(c)))
    }
    fn create_window(
        &self,
        class: &WindowClass,
        title: &str,
        ex_style: u32,
        style: u32,
        parent: Option<Hwnd>,
        w: i32,
        h: i32,
    ) -> Result<Hwnd, String> {
        let c = class
            .inner
            .downcast_ref::<win_ui::WindowClass>()
            .ok_or_else(|| "窗口类句柄不属于宿主".to_string())?;
        win_ui::create_window(c, title, ex_style, style, parent, w, h)
    }
    fn destroy_window(&self, h: Hwnd) -> bool {
        win_ui::destroy_window(h)
    }
    fn show_window(&self, h: Hwnd, show: bool) {
        win_ui::show_window(h, show);
    }
    fn invalidate_rect(&self, h: Hwnd) {
        win_ui::invalidate_rect(h);
    }
    fn update_window(&self, h: Hwnd) {
        win_ui::update_window(h);
    }
    fn post_message(&self, h: Hwnd, msg: u32, wparam: usize, lparam: isize) -> bool {
        win_ui::post_message(h, msg, wparam, lparam)
    }
    fn def_window_proc(&self, h: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
        win_ui::def_window_proc(h, msg, wparam, lparam)
    }
    fn post_quit_message(&self, code: i32) {
        win_ui::post_quit_message(code);
    }
    fn get_parent(&self, h: Hwnd) -> Option<Hwnd> {
        win_ui::get_parent(h)
    }
    fn set_parent(&self, h: Hwnd, parent: Option<Hwnd>) {
        win_ui::set_parent(h, parent);
    }
    fn window_style(&self, h: Hwnd) -> u32 {
        win_ui::window_style(h)
    }
    fn set_window_style(&self, h: Hwnd, style: u32) {
        win_ui::set_window_style(h, style);
    }
    fn window_ex_style(&self, h: Hwnd) -> u32 {
        win_ui::window_ex_style(h)
    }
    fn set_window_ex_style(&self, h: Hwnd, style: u32) {
        win_ui::set_window_ex_style(h, style);
    }
    fn set_window_pos(
        &self,
        h: Hwnd,
        insert_after: Option<Hwnd>,
        x: i32,
        y: i32,
        w: i32,
        hgt: i32,
        flags: u32,
    ) -> bool {
        win_ui::set_window_pos(h, insert_after, x, y, w, hgt, flags)
    }
    fn window_rect(&self, h: Hwnd) -> Option<Rect> {
        win_ui::window_rect(h).map(rect_from)
    }
    fn client_rect(&self, h: Hwnd) -> Option<Rect> {
        win_ui::client_rect(h).map(rect_from)
    }
    fn screen_size(&self) -> (i32, i32) {
        win_ui::screen_size()
    }
    fn set_layered_window_alpha(&self, h: Hwnd, alpha: u8) -> Result<(), String> {
        win_ui::set_layered_window_alpha(h, alpha)
    }
    fn dpi_for_window(&self, h: Hwnd) -> u32 {
        win_ui::dpi_for_window(h)
    }
    fn set_thread_dpi_awareness(&self) -> isize {
        win_ui::set_thread_dpi_awareness()
    }
    fn monitor_work_area(&self, h: Hwnd) -> Rect {
        rect_from(win_ui::monitor_work_area(h))
    }
    fn find_desktop_workerw(&self) -> Option<Hwnd> {
        win_ui::find_desktop_workerw()
    }
    fn get_message(&self) -> Option<WindowMsg> {
        win_ui::get_message().map(|m| {
            let (message, wparam, lparam) = (m.message(), m.wparam(), m.lparam());
            WindowMsg::new(Box::new(m), message, wparam, lparam)
        })
    }
    fn dispatch_message(&self, msg: &WindowMsg) {
        if let Some(m) = msg.inner.downcast_ref::<win_ui::WindowMsg>() {
            win_ui::dispatch_message(m);
        }
    }
    fn pump_pending_messages_except_session(&self) {
        win_ui::pump_pending_messages_except_session();
    }
    fn begin_paint(&self, h: Hwnd) -> Option<(Hdc, PaintToken)> {
        win_ui::begin_paint(h).map(|(hdc, token)| (hdc, PaintToken::new(Box::new(token))))
    }
    fn end_paint(&self, h: Hwnd, token: PaintToken) {
        if let Ok(t) = token.inner.downcast::<win_ui::PaintToken>() {
            win_ui::end_paint(h, *t);
        }
    }
    fn measure_text_dc(&self, hdc: Hdc, text: &str) -> i32 {
        win_ui::measure_text_dc(hdc, text)
    }
    fn get_dc(&self, h: Hwnd) -> Option<Hdc> {
        win_ui::get_dc(h)
    }
    fn release_dc(&self, h: Hwnd, hdc: Hdc) {
        win_ui::release_dc(h, hdc);
    }
    fn select_object(&self, hdc: Hdc, obj: GdiObj) -> GdiObj {
        win_ui::select_object(hdc, obj)
    }
    fn delete_object(&self, obj: GdiObj) {
        win_ui::delete_object(obj);
    }
    fn make_font(&self, px: i32) -> Option<GdiObj> {
        win_ui::make_font(px)
    }
    fn create_solid_brush(&self, color: Color) -> GdiObj {
        win_ui::create_solid_brush(color)
    }
    fn fill_rect(&self, hdc: Hdc, rect: &Rect, brush: GdiObj) {
        let r = win_ui::Rect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        win_ui::fill_rect(hdc, &r, brush);
    }
    fn set_bk_transparent(&self, hdc: Hdc) {
        win_ui::set_bk_transparent(hdc);
    }
    fn set_text_color(&self, hdc: Hdc, color: Color) {
        win_ui::set_text_color(hdc, color);
    }
    fn text_out(&self, hdc: Hdc, x: i32, y: i32, text: &str) -> bool {
        win_ui::text_out(hdc, x, y, text)
    }
    fn menu_popup(&self) -> Option<Box<dyn HostMenu>> {
        win_ui::Menu::popup().map(|m| {
            Box::new(RealMenu(std::sync::Arc::new(std::sync::Mutex::new(Some(m)))))
                as Box<dyn HostMenu>
        })
    }
}
