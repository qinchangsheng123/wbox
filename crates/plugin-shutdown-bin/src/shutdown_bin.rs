// 关机清回收站插件 v1.1.3：高优先级两阶段同步阻拦 + 竞态与原子写修复
//
// 为什么之前「不好用」：
//   1. 原 SHUTDOWN_LEVEL = 0x100 排在普通进程甚至 Explorer 之后，且 desktop_hud 也会覆写 0x100，
//      导致关机时 Shell COM / Explorer 先退，SHEmptyRecycleBinW 挂死或被强杀。现提升至 0x3FF。
//   2. 原 WM_ENDSESSION 发完异步线程后立即 return LRESULT(0)——Windows 规范下 WM_ENDSESSION
//      返回意味着进程已收尾完毕，csrss 立即强杀进程。现改为 WM_QUERYENDSESSION 先行 4s 快清；
//      超时未完则在 WM_ENDSESSION 内同步等待 done_cv（上限 max_wait_sec）直到清完才返回。
//   3. 修复启动窗口 CreateWindowExW 与热禁用/热重载之间的竞态及 last_clean.json 非原子写。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use wbox_core::config::{Config, ShutdownBinConf};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use wbox_core::win_util::{atomic_write_bytes, wide};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, SetBkMode,
    SetTextColor, TextOutW, UpdateWindow, HBRUSH, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::System::Threading::SetProcessShutdownParameters;
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, SHQueryRecycleBinW, SHQUERYRBINFO};
use windows::Win32::UI::WindowsAndMessaging as uwm;

static CLASS_SEQ: AtomicU32 = AtomicU32::new(1);

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const QUERY_WAIT_SEC: u64 = 4;
const BLOCK_W: i32 = 420;
const BLOCK_H: i32 = 120;
/// 最高用户级关机优先级（0x3FF），确保在 Explorer/Shell 退出前清空回收站。
const SHUTDOWN_LEVEL: u32 = 0x3FF;
const SHERB_FLAGS: u32 = 0x1 | 0x2 | 0x4; // NOCONFIRMATION | NOPROGRESSUI | NOSOUND
const HR_ALREADY_EMPTY: u32 = 0x8000_FFFF;

struct Shared {
    cfg: Mutex<ShutdownBinConf>,
    hwnd: Mutex<Option<isize>>,
    stopping: AtomicBool,
    watcher_alive: (Mutex<bool>, Condvar),
    epoch: AtomicU64,
    clean_started: Mutex<bool>,
    done: Mutex<bool>,
    done_cv: Condvar,
    log: wbox_core::events::EventLog,
    app_dir: std::path::PathBuf,
}

impl Shared {
    fn log(&self, msg: &str) {
        self.log.write("shutdown_bin", msg);
    }

    fn wait_exit(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut alive = lock_or(&self.watcher_alive.0);
        while *alive {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, res) = self
                .watcher_alive
                .1
                .wait_timeout(alive, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            alive = guard;
            if res.timed_out() && *alive {
                return;
            }
        }
    }
}

thread_local! {
    static SHARED: RefCell<Option<Arc<Shared>>> = RefCell::new(None);
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(ShutdownBinPlugin {
        cfg: ShutdownBinConf::default(),
        watcher: None,
        shared: None,
    })
}

pub struct ShutdownBinPlugin {
    cfg: ShutdownBinConf,
    watcher: Option<std::thread::JoinHandle<()>>,
    shared: Option<Arc<Shared>>,
}

fn classify_clean_ok(before_items: Option<i64>, hr: u32) -> bool {
    hr == 0 || (before_items == Some(0) && (hr == HR_ALREADY_EMPTY || hr == 1))
}

fn query_recycle_bin() -> Option<(i64, i64)> {
    unsafe {
        let mut info = SHQUERYRBINFO::default();
        info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
        SHQueryRecycleBinW(PCWSTR::null(), &mut info).ok()?;
        Some((info.i64NumItems, info.i64Size))
    }
}

fn empty_recycle_bin() -> u32 {
    unsafe {
        match SHEmptyRecycleBinW(None, PCWSTR::null(), SHERB_FLAGS) {
            Ok(()) => 0,
            Err(e) => e.code().0 as u32,
        }
    }
}

fn clean_worker(shared: Arc<Shared>, epoch: u64, logoff: bool) {
    if shared.epoch.load(Ordering::SeqCst) != epoch {
        shared.log("关机已取消，本轮回收站清理作废（不落盘、不发事件）");
        finish_clean(&shared);
        return;
    }
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() });
    let t0 = Instant::now();
    let before = query_recycle_bin();
    let hr = empty_recycle_bin();
    if shared.epoch.load(Ordering::SeqCst) != epoch {
        shared.log("关机在清理途中被取消，本轮结果作废");
        finish_clean(&shared);
        return;
    }
    let dur_ms = t0.elapsed().as_millis() as u64;
    let before_items = before.map(|(n, _)| n);
    let ok = classify_clean_ok(before_items, hr);
    let (items, bytes) = before.unwrap_or((-1, -1));
    if before_items == Some(0) {
        shared.log(&format!("回收站本来就是空的，无需清理（hr=0x{:08X}）", hr));
    }
    shared.log(&format!(
        "回收站清理{}：清理前 {} 项 / {:.1} MB，耗时 {:.1} 秒（hr=0x{:08X}，{}）",
        if ok { "成功" } else { "失败" },
        items,
        bytes as f64 / 1048576.0,
        dur_ms as f64 / 1000.0,
        hr,
        if logoff { "trigger=logoff" } else { "trigger=shutdown" }
    ));
    let rec = serde_json::json!({
        "at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        "ok": ok,
        "hr": hr,
        "items": items,
        "bytes": bytes,
        "dur_ms": dur_ms,
        "trigger": if logoff { "logoff" } else { "shutdown" },
    });
    let _ = atomic_write_bytes(
        &shared.app_dir.join("data").join("last_clean.json"),
        rec.to_string().as_bytes(),
    );
    finish_clean(&shared);
}

fn finish_clean(shared: &Arc<Shared>) {
    let mut d = lock_or(&shared.done);
    *d = true;
    shared.done_cv.notify_all();
}

fn start_clean(shared: &Arc<Shared>, logoff: bool) {
    let mut started = lock_or(&shared.clean_started);
    if *started {
        return;
    }
    *started = true;
    *lock_or(&shared.done) = false;
    shared.log(&format!(
        "收到{}通知，开始清空回收站",
        if logoff { "注销" } else { "关机/重启" }
    ));
    let epoch = shared.epoch.load(Ordering::SeqCst);
    let worker_shared = shared.clone();
    std::thread::spawn(move || clean_worker(worker_shared, epoch, logoff));
}

fn release_block(hwnd: HWND) {
    unsafe {
        let _ = uwm::ShowWindow(hwnd, uwm::SW_HIDE);
        let _ = ShutdownBlockReasonDestroy(hwnd);
    }
}

fn paint_wait_window(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if !hdc.is_invalid() {
            let mut rc = RECT::default();
            let _ = uwm::GetClientRect(hwnd, &mut rc);
            let bg: HBRUSH = CreateSolidBrush(COLORREF(0x0024_201E));
            let _ = FillRect(hdc, &rc, bg);
            let _ = DeleteObject(bg.into());
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(0x00F2_F2F2));
            let msg_w = wide("WBOX 正在清空回收站，请稍候…");
            let text_len = msg_w.len().saturating_sub(1) as i32;
            let _ = TextOutW(hdc, 28, (BLOCK_H / 2 - 12).max(16), &msg_w[..text_len as usize]);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    SHARED.with(|cell| {
        let shared = match cell.borrow().as_ref() {
            Some(s) => s.clone(),
            None => return uwm::DefWindowProcW(hwnd, msg, wparam, lparam),
        };
        match msg {
            uwm::WM_PAINT => {
                paint_wait_window(hwnd);
                LRESULT(0)
            }
            uwm::WM_QUERYENDSESSION => {
                let logoff = (lparam.0 as u32 & uwm::ENDSESSION_LOGOFF) != 0;
                let cfg = lock_or(&shared.cfg).clone();
                if cfg.enabled && !logoff {
                    if let Some((0, _)) = query_recycle_bin() {
                        *lock_or(&shared.clean_started) = true;
                        finish_clean(&shared);
                        shared.log("回收站已空，直接放行关机");
                        return LRESULT(1);
                    }
                    let reason_w = wide("WBOX-rs 正在清空回收站，马上就好…");
                    let _ = ShutdownBlockReasonCreate(hwnd, PCWSTR::from_raw(reason_w.as_ptr()));
                    start_clean(&shared, logoff);
                    let deadline = Instant::now() + Duration::from_secs(QUERY_WAIT_SEC);
                    let mut done = lock_or(&shared.done);
                    while !*done && Instant::now() < deadline {
                        let remain = deadline.saturating_duration_since(Instant::now());
                        let (g, _) = shared
                            .done_cv
                            .wait_timeout(done, remain.min(Duration::from_millis(100)))
                            .unwrap_or_else(|e| e.into_inner());
                        done = g;
                    }
                    if *done {
                        let _ = ShutdownBlockReasonDestroy(hwnd);
                    }
                }
                LRESULT(1)
            }
            uwm::WM_ENDSESSION => {
                let logoff = (lparam.0 as u32 & uwm::ENDSESSION_LOGOFF) != 0;
                if wparam.0 != 0 {
                    let cfg = lock_or(&shared.cfg).clone();
                    if cfg.enabled && !logoff {
                        if !*lock_or(&shared.done) {
                            start_clean(&shared, logoff);
                        }
                        if !*lock_or(&shared.done) {
                            let reason_w = wide("WBOX-rs 正在清空回收站，马上就好…");
                            let _ = ShutdownBlockReasonCreate(
                                hwnd,
                                PCWSTR::from_raw(reason_w.as_ptr()),
                            );
                            let cx = uwm::GetSystemMetrics(uwm::SM_CXSCREEN);
                            let cy = uwm::GetSystemMetrics(uwm::SM_CYSCREEN);
                            let _ = uwm::SetWindowPos(
                                hwnd,
                                Some(HWND(usize::MAX as *mut core::ffi::c_void)),
                                (cx - BLOCK_W).max(0) / 2,
                                (cy - BLOCK_H).max(0) / 2,
                                BLOCK_W,
                                BLOCK_H,
                                uwm::SWP_NOACTIVATE | uwm::SWP_SHOWWINDOW,
                            );
                            let _ = InvalidateRect(Some(hwnd), None, false);
                            let _ = UpdateWindow(hwnd);
                            let wait_sec = cfg.max_wait_sec.max(5) as u64;
                            shared.log(&format!(
                                "清理仍在进行，同步等待完成并挂起关机（最长 {} 秒）",
                                wait_sec
                            ));
                            let epoch_now = shared.epoch.load(Ordering::SeqCst);
                            let deadline = Instant::now() + Duration::from_secs(wait_sec);
                            let mut done = lock_or(&shared.done);
                            while !*done
                                && !shared.stopping.load(Ordering::SeqCst)
                                && shared.epoch.load(Ordering::SeqCst) == epoch_now
                            {
                                let now = Instant::now();
                                if now >= deadline {
                                    break;
                                }
                                let remain = deadline - now;
                                let (g, _) = shared
                                    .done_cv
                                    .wait_timeout(done, remain.min(Duration::from_millis(100)))
                                    .unwrap_or_else(|e| e.into_inner());
                                done = g;
                            }
                            if !*done {
                                shared.log(&format!(
                                    "清理超过 {} 秒未完成，先放行关机（后台线程继续收尾）",
                                    wait_sec
                                ));
                            }
                            drop(done);
                        }
                        release_block(hwnd);
                    } else {
                        shared.log("收到结束会话通知，按设置跳过清理");
                    }
                } else {
                    release_block(hwnd);
                    *lock_or(&shared.clean_started) = false;
                    *lock_or(&shared.done) = false;
                    shared.epoch.fetch_add(1, Ordering::SeqCst);
                    shared.log("系统关机被取消，已放行");
                }
                LRESULT(0)
            }
            uwm::WM_CLOSE => {
                release_block(hwnd);
                let _ = uwm::DestroyWindow(hwnd);
                LRESULT(0)
            }
            uwm::WM_DESTROY => {
                *lock_or(&shared.hwnd) = None;
                uwm::PostQuitMessage(0);
                LRESULT(0)
            }
            _ => uwm::DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    })
}

struct WatcherExitGuard(Arc<Shared>);
impl Drop for WatcherExitGuard {
    fn drop(&mut self) {
        SHARED.with(|cell| *cell.borrow_mut() = None);
        {
            *lock_or(&self.0.watcher_alive.0) = false;
        }
        self.0.watcher_alive.1.notify_all();
    }
}

fn should_abort_startup(shared: &Shared) -> bool {
    shared.stopping.load(Ordering::SeqCst)
}

fn watcher_main(shared: Arc<Shared>) {
    let _exit_guard = WatcherExitGuard(shared.clone());
    if should_abort_startup(&shared) {
        return;
    }
    SHARED.with(|cell| *cell.borrow_mut() = Some(shared.clone()));
    unsafe {
        let _ = SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0);
        let Ok(hinst) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
            shared.log("GetModuleHandleW 失败（监听线程退出）");
            return;
        };
        let mut wc = uwm::WNDCLASSW::default();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst.into();
        let cls_w = {
            let mut chosen = None;
            for _ in 0..4096 {
                let seq = CLASS_SEQ.fetch_add(1, Ordering::SeqCst);
                let name = format!("WBOX_rs_shutdown_bin_{}_{}", std::process::id(), seq);
                let w = wide(&name);
                wc.lpszClassName = PCWSTR::from_raw(w.as_ptr());
                if uwm::RegisterClassW(&wc) != 0 {
                    chosen = Some(w);
                    break;
                }
            }
            match chosen {
                Some(w) => w,
                None => {
                    shared.log("RegisterClassW 失败（监听线程退出）");
                    return;
                }
            }
        };
        let title_w = wide("WBOX-rs 回收站");
        let hwnd = uwm::CreateWindowExW(
            uwm::WINDOW_EX_STYLE(0),
            PCWSTR::from_raw(cls_w.as_ptr()),
            PCWSTR::from_raw(title_w.as_ptr()),
            uwm::WINDOW_STYLE(0), // 隐藏顶层窗口（不能用 HWND_MESSAGE：收不到关机广播）
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        );
        match hwnd {
            Ok(h) => {
                if should_abort_startup(&shared) {
                    let _ = uwm::DestroyWindow(h);
                    let _ = uwm::UnregisterClassW(
                        PCWSTR::from_raw(cls_w.as_ptr()),
                        Some(hinst.into()),
                    );
                    return;
                }
                *lock_or(&shared.hwnd) = Some(h.0 as isize);
                shared.log(&format!(
                    "关机监听已就绪（hwnd={:?}，level=0x{:X}，注销不清理）",
                    *lock_or(&shared.hwnd),
                    SHUTDOWN_LEVEL
                ));
            }
            Err(e) => {
                shared.log(&format!("CreateWindowExW 失败：{}（监听线程退出）", e));
                let _ = uwm::UnregisterClassW(PCWSTR::from_raw(cls_w.as_ptr()), Some(hinst.into()));
                return;
            }
        }
        let mut msg = uwm::MSG::default();
        loop {
            let r = uwm::GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            let _ = uwm::TranslateMessage(&msg);
            uwm::DispatchMessageW(&msg);
        }
        *lock_or(&shared.hwnd) = None;
        let _ = uwm::UnregisterClassW(PCWSTR::from_raw(cls_w.as_ptr()), Some(hinst.into()));
    }
}

impl Plugin for ShutdownBinPlugin {
    fn id(&self) -> &'static str {
        "shutdown_bin"
    }
    fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn on_config(&mut self, cfg: &Config) {
        self.cfg = cfg.shutdown_bin.clone();
        if let Some(shared) = &self.shared {
            *lock_or(&shared.cfg) = self.cfg.clone();
            if !self.cfg.enabled {
                shared.stopping.store(true, Ordering::SeqCst);
                if let Some(h) = lock_or(&shared.hwnd).take() {
                    unsafe {
                        let _ = uwm::PostMessageW(
                            Some(HWND(h as *mut core::ffi::c_void)),
                            uwm::WM_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                shared.wait_exit(Duration::from_millis(500));
                shared.log("关机清回收站已热禁用，已关闭监听窗口与线程");
                self.watcher = None;
                self.shared = None;
            }
        }
    }

    fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}

    fn on_tick(&mut self, env: &mut TickEnv) {
        if self.cfg.enabled && self.watcher.is_none() {
            let _ = env.now.elapsed();
            let shared = Arc::new(Shared {
                cfg: Mutex::new(self.cfg.clone()),
                hwnd: Mutex::new(None),
                stopping: AtomicBool::new(false),
                watcher_alive: (Mutex::new(true), Condvar::new()),
                epoch: AtomicU64::new(0),
                clean_started: Mutex::new(false),
                done: Mutex::new(false),
                done_cv: Condvar::new(),
                log: env.log.clone(),
                app_dir: env.app_dir.to_path_buf(),
            });
            self.shared = Some(shared.clone());
            self.watcher = Some(std::thread::spawn(move || watcher_main(shared)));
        }
    }

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        if let Some(shared) = &self.shared {
            shared.stopping.store(true, Ordering::SeqCst);
            let hwnd = lock_or(&shared.hwnd).take();
            if let Some(h) = hwnd {
                unsafe {
                    let _ = uwm::PostMessageW(
                        Some(HWND(h as *mut core::ffi::c_void)),
                        uwm::WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                shared.wait_exit(Duration::from_millis(500));
                log("回收站监听已收摊");
            }
        }
        self.watcher = None;
        self.shared = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_hr_classification() {
        assert!(classify_clean_ok(Some(0), 0));
        assert!(classify_clean_ok(Some(0), HR_ALREADY_EMPTY));
        assert!(classify_clean_ok(Some(0), 1));
        assert!(!classify_clean_ok(Some(3), 0x8000_0005));
        assert!(!classify_clean_ok(None, HR_ALREADY_EMPTY));
    }

    #[test]
    fn stopping_flag_cancels_startup_race() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-race-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let shared = Arc::new(Shared {
            cfg: Mutex::new(ShutdownBinConf { enabled: true, max_wait_sec: 15 }),
            hwnd: Mutex::new(None),
            stopping: AtomicBool::new(true),
            watcher_alive: (Mutex::new(true), Condvar::new()),
            epoch: AtomicU64::new(0),
            clean_started: Mutex::new(false),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
            log: wbox_core::events::EventLog::new(&dir),
            app_dir: dir.clone(),
        });
        assert!(should_abort_startup(&shared));
        watcher_main(shared.clone());
        assert!(!*lock_or(&shared.watcher_alive.0), "stopping=true 时 watcher 必须立刻退出并通知");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_disable_updates_shared_cfg_and_drops_shared() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-dis-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let shared = Arc::new(Shared {
            cfg: Mutex::new(ShutdownBinConf { enabled: true, max_wait_sec: 15 }),
            hwnd: Mutex::new(None),
            stopping: AtomicBool::new(false),
            watcher_alive: (Mutex::new(false), Condvar::new()),
            epoch: AtomicU64::new(0),
            clean_started: Mutex::new(false),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
            log: wbox_core::events::EventLog::new(&dir),
            app_dir: dir.clone(),
        });
        let shared_ref = shared.clone();
        let mut p = ShutdownBinPlugin {
            cfg: ShutdownBinConf { enabled: true, max_wait_sec: 15 },
            watcher: None,
            shared: Some(shared),
        };
        let mut cfg = Config::default();
        cfg.shutdown_bin.enabled = false;
        p.on_config(&cfg);
        assert!(!p.enabled());
        assert!(!shared_ref.cfg.lock().unwrap().enabled, "shared.cfg 必须同步为 false");
        assert!(shared_ref.stopping.load(Ordering::SeqCst));
        assert!(p.shared.is_none(), "禁用后 shared 引用必须清理");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
